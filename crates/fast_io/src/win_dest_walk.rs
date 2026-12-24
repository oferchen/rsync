//! Resolves the parent of a destination entry below the entered destination
//! on Windows, the way rsync's secure walk does.
//!
//! Each directory is looked up by itself. A relative symlink is followed while
//! it stays below the destination. An absolute target, a target from the root
//! of the drive, a junction, a rise above the destination and too many links
//! are refused, so nothing behind such a link is written or deleted.
//!
//! The walk returns a path, not a handle: a directory that is replaced by a
//! link between the walk and the call that uses the path is not noticed.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/syscall.c:3103-3177` `ds_descend()` - the rule for one name.
//! - `rsync-3.5.2/syscall.c:3178-3189` `ds_walk_path()` - a link's target.

use std::borrow::Cow;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::confinement::Placement;
use crate::reparse_point::{LinkTarget, link_target};

/// upstream: `rsync-3.5.2/syscall.c:3004` `SECURE_OPEN_MAXSYMLINKS`.
pub(crate) const MAX_LINKS: usize = 40;

/// The refusal: `WSAELOOP`, which Cygwin reports as `ELOOP`.
pub(crate) const REFUSED: i32 = 10_062;

pub(crate) fn refused() -> io::Error {
    io::Error::from_raw_os_error(REFUSED)
}

/// What to do with a path that is not below the entered destination.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outside {
    /// The path may lie elsewhere, such as an alternate basis directory.
    Allowed,
    /// The path is an entry of the destination, so it must be below it.
    Refused,
}

/// `path` with its parent resolved below the entered destination.
///
/// It is `path` itself when no destination was entered, when `path` is that
/// destination, and with `--insecure-links`.
///
/// # Errors
///
/// The refusal of a link or of a path outside, or the error of a lookup.
pub(crate) fn resolve(path: &Path, outside: Outside) -> io::Result<Cow<'_, Path>> {
    // upstream: syscall.c:126-127 secure_relpath_active()
    if crate::confinement::session_optout_allowed() {
        return Ok(Cow::Borrowed(path));
    }
    let (root, relative) = match crate::confinement::place_in_destination(path) {
        Placement::Below(root, relative) => (root, relative),
        Placement::Outside if outside == Outside::Refused => return Err(refused()),
        Placement::Outside | Placement::NotEntered => return Ok(Cow::Borrowed(path)),
    };
    let Some(leaf) = relative.file_name() else {
        return Ok(Cow::Borrowed(path));
    };
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    Ok(Cow::Owned(walk(&root, parent)?.join(leaf)))
}

/// `path`, a directory of the destination, with every link resolved, its own
/// name included.
///
/// It is `path` itself in the cases named at [`resolve`], and when it is not
/// below the entered destination.
///
/// # Errors
///
/// The refusal of a link that leaves the destination, or a lookup's error.
pub(crate) fn resolve_directory(path: &Path) -> io::Result<Cow<'_, Path>> {
    if crate::confinement::session_optout_allowed() {
        return Ok(Cow::Borrowed(path));
    }
    match crate::confinement::place_in_destination(path) {
        Placement::Below(root, relative) => walk(&root, &relative).map(Cow::Owned),
        Placement::Outside | Placement::NotEntered => Ok(Cow::Borrowed(path)),
    }
}

/// The directory `relative` names below `root`, free of links.
fn walk(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    let mut depth = 0usize;
    let mut links = 0usize;
    let mut pending = Vec::new();
    push_names(&mut pending, relative)?;
    while let Some(name) = pending.pop() {
        if name == ".." {
            if depth == 0 {
                return Err(refused());
            }
            current.pop();
            depth -= 1;
            continue;
        }
        let next = current.join(name);
        if std::fs::symlink_metadata(&next)?.is_symlink() {
            match link_target(&next)? {
                // A mounted folder is a directory for Cygwin, so rsync enters it
                // (winsup/cygwin/path.cc:2638-2644). A junction made by hand to
                // the root of a volume holds the same data; nothing tells the
                // two apart, so it is entered as well.
                LinkTarget::Volume(_) => {}
                LinkTarget::Relative(target) if links < MAX_LINKS => {
                    links += 1;
                    push_names(&mut pending, &target)?;
                    continue;
                }
                LinkTarget::Relative(_) | LinkTarget::Other => return Err(refused()),
            }
        }
        current = next;
        depth += 1;
    }
    Ok(current)
}

/// Puts the names of `path` on `pending`, the first one on top.
pub(crate) fn push_names(pending: &mut Vec<OsString>, path: &Path) -> io::Result<()> {
    let start = pending.len();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir | Component::Normal(_) => {
                pending.push(component.as_os_str().to_os_string());
            }
            Component::RootDir | Component::Prefix(_) => return Err(refused()),
        }
    }
    pending[start..].reverse();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::fs::symlink_dir;

    /// `root/real/deep` below the destination and `outside/deep` beside it.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("real").join("deep")).expect("real");
        fs::create_dir_all(temp.path().join("outside").join("deep")).expect("outside");
        (temp, root)
    }

    fn assert_refused(root: &Path, relative: &str) {
        let error = walk(root, Path::new(relative)).expect_err(relative);
        assert_eq!(error.raw_os_error(), Some(REFUSED), "{relative}: {error}");
    }

    #[test]
    fn a_link_that_stays_below_the_root_is_followed() {
        let (_temp, root) = fixture();
        symlink_dir("real", root.join("a")).expect("link");
        symlink_dir(r"..\a\deep\..", root.join("real").join("b")).expect("link");
        for name in ["real", "a", r"a\b", r"real\b"] {
            assert_eq!(walk(&root, Path::new(name)).expect(name), root.join("real"));
        }
        assert_eq!(walk(&root, Path::new("")).expect("root"), root);
    }

    /// Everything that leaves the root is refused, also for a directory
    /// further down, and also when the target would come back into the root.
    #[test]
    fn a_link_that_leaves_the_root_is_refused() {
        let (temp, root) = fixture();
        let outside = temp.path().join("outside");
        symlink_dir(r"..\outside", root.join("up")).expect("link");
        symlink_dir(r"..\root\real", root.join("back")).expect("link");
        symlink_dir(&outside, root.join("absolute")).expect("link");
        let mut from_drive = outside.components();
        from_drive.next();
        symlink_dir(from_drive.as_path(), root.join("drive")).expect("link");
        let made = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(root.join("junction"))
            .arg(&outside)
            .output()
            .expect("run mklink");
        assert!(made.status.success(), "{made:?}");
        for name in ["up", "back", "absolute", "drive", "junction"] {
            assert!(fs::read_dir(root.join(name)).is_ok(), "{name} is usable");
            assert_refused(&root, name);
            assert_refused(&root, &format!(r"{name}\deep"));
        }
        assert_refused(&root, "..");
    }

    /// Every spelling of the destination is recognised, or a link below it
    /// would go unchecked. A path elsewhere is refused for an entry.
    #[test]
    fn each_spelling_of_the_destination_is_recognised() {
        let (temp, root) = fixture();
        symlink_dir(r"..\outside", root.join("link")).expect("link");
        std::env::set_current_dir(temp.path()).expect("enter the fixture");
        let full = std::path::absolute("root").expect("full path");
        let drive = full.to_str().expect("text").get(..2).expect("drive");
        let spellings = [
            "root".to_owned(),
            r".\root".to_owned(),
            "./root/".to_owned(),
            r"root\.".to_owned(),
            r"none\..\root".to_owned(),
            r"root\real\..".to_owned(),
            format!("{drive}root"),
            full.display().to_string(),
            format!(r"\\?\{}", full.display()),
            "ROOT".to_owned(),
            full.display().to_string().to_uppercase(),
            full.display().to_string().to_lowercase(),
        ];
        for entered in &spellings {
            crate::confinement::set_entered_destination(Path::new(entered)).expect("enter");
            for spelling in &spellings {
                let entry = Path::new(spelling).join("link").join("f");
                for outside in [Outside::Allowed, Outside::Refused] {
                    let error = resolve(&entry, outside).expect_err(spelling);
                    assert_eq!(error.raw_os_error(), Some(REFUSED), "{entered} {spelling}");
                }
                let entry = Path::new(spelling).join("real").join("f");
                resolve(&entry, Outside::Refused).expect(spelling);
                let link = Path::new(spelling).join("link");
                assert!(resolve_directory(&link).is_err(), "{entered} {spelling}");
                resolve_directory(Path::new(spelling)).expect(spelling);
            }
            for elsewhere in [r"outside\old", r"root\..\outside\old", "rootless"] {
                let path = Path::new(elsewhere);
                assert!(resolve(path, Outside::Refused).is_err(), "{elsewhere}");
                assert_eq!(resolve(path, Outside::Allowed).expect(elsewhere), path);
            }
        }
        crate::confinement::clear_entered_destination();
        let path = Path::new(r"outside\old");
        assert_eq!(
            resolve(path, Outside::Refused).expect("no destination"),
            path
        );
        std::env::set_current_dir(std::env::temp_dir()).expect("leave the fixture");
    }

    /// Gives `dir`\`long` the short name `short`. A volume may not make short
    /// names by itself; without one the caller would prove nothing, so it fails.
    fn assert_short_name(dir: &Path, long: &str, short: &str) {
        if !dir.join(short).exists() {
            let set = std::process::Command::new("fsutil")
                .args(["file", "setshortname"])
                .arg(dir.join(long))
                .arg(short)
                .output()
                .expect("run fsutil");
            assert!(
                dir.join(short).exists(),
                "this test needs a volume with short names: {set:?}"
            );
        }
        assert!(
            crate::same_fs::same_directory(&dir.join(long), &dir.join(short)),
            "{short} is another directory than {long}"
        );
    }

    /// A short name is the same place as its long name, for the destination and
    /// for a directory above it. A neighbour with a similar one is not.
    #[test]
    fn a_short_name_of_the_destination_is_recognised() {
        let temp = tempfile::tempdir().expect("tempdir");
        let above = temp.path().join("directory above the destination");
        let root = above.join("destination with a long name");
        fs::create_dir_all(root.join("real")).expect("real");
        fs::create_dir_all(above.join("outside")).expect("outside");
        symlink_dir(r"..\outside", root.join("link with a long name")).expect("link");
        assert_short_name(temp.path(), "directory above the destination", "DIRECT~1");
        assert_short_name(&above, "destination with a long name", "DESTIN~1");
        fs::create_dir_all(above.join("destination of another run")).expect("neighbour");
        assert_short_name(&above, "destination of another run", "DESTIN~2");
        let spellings = [
            root.clone(),
            fs::canonicalize(&root).expect("long names only"),
            above.join("DESTIN~1"),
            above.join("destin~1"),
            temp.path().join(r"DIRECT~1\destination with a long name"),
            temp.path().join(r"DIRECT~1\DESTIN~1"),
        ];
        for entered in &spellings {
            crate::confinement::set_entered_destination(entered).expect("enter");
            for spelling in &spellings {
                let row = format!("{} in {}", spelling.display(), entered.display());
                for outside in [Outside::Allowed, Outside::Refused] {
                    let entry = spelling.join("link with a long name").join("f");
                    let error = resolve(&entry, outside).expect_err(&row);
                    assert_eq!(error.raw_os_error(), Some(REFUSED), "{row}");
                }
                resolve(&spelling.join("real").join("f"), Outside::Refused).expect(&row);
            }
            for neighbour in ["DESTIN~2", "destination of another run", "outside"] {
                let path = above.join(neighbour).join("f");
                assert!(resolve(&path, Outside::Refused).is_err(), "{neighbour}");
                assert_eq!(resolve(&path, Outside::Allowed).expect(neighbour), path);
            }
        }
        crate::confinement::clear_entered_destination();
    }

    /// The calls for a destination path refuse one behind a link that leaves
    /// the destination, and the two that set an attribute refuse the linked
    /// directory itself.
    #[test]
    fn no_call_for_a_destination_path_reaches_behind_a_leaving_link() {
        use crate::destination_at as at;
        let (temp, root) = fixture();
        let old = temp.path().join("outside").join("old");
        fs::write(&old, "o").expect("old");
        fs::write(root.join("real").join("old"), "o").expect("old inside");
        symlink_dir(r"..\outside", root.join("link")).expect("link");
        crate::confinement::set_entered_destination(&root).expect("enter");
        let epoch = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        let state = |path: &Path| {
            let found = fs::metadata(path).expect("outside");
            (
                found.modified().expect("time"),
                found.permissions().readonly(),
            )
        };
        let before = (state(&old), state(&temp.path().join("outside")));
        type Call = Box<dyn Fn(&Path) -> io::Result<()>>;
        let calls: [(&str, Call); 6] = [
            (
                "entry_metadata",
                Box::new(|p| at::entry_metadata(p).map(drop)),
            ),
            (
                "symlink_metadata",
                Box::new(|p| at::symlink_metadata(p).map(drop)),
            ),
            ("metadata", Box::new(|p| at::metadata(p).map(drop))),
            ("set_mtime", Box::new(move |p| at::set_mtime(p, epoch))),
            (
                "set_permissions",
                Box::new(|p| at::set_permissions(p, 0o644)),
            ),
            ("remove_file_secure", Box::new(at::remove_file_secure)),
        ];
        for (name, call) in &calls {
            let refused = call(&root.join("link").join("old"));
            assert!(
                refused.as_ref().is_err_and(crate::is_symlink_refusal),
                "{name}: {refused:?}"
            );
            call(&root.join("real").join("old")).expect(name);
        }
        for refused in [
            at::set_mtime(&root.join("link"), epoch),
            at::set_permissions(&root.join("link"), 0o444),
        ] {
            assert!(
                refused.as_ref().is_err_and(crate::is_symlink_refusal),
                "{refused:?}"
            );
        }
        assert_eq!(
            (state(&old), state(&temp.path().join("outside"))),
            before,
            "changed outside"
        );
        crate::confinement::clear_entered_destination();
    }

    #[test]
    fn a_loop_of_links_is_refused() {
        let (_temp, root) = fixture();
        symlink_dir("two", root.join("one")).expect("link");
        symlink_dir("one", root.join("two")).expect("link");
        assert_refused(&root, "one");
    }

    #[test]
    fn a_missing_directory_is_reported_as_missing() {
        let (_temp, root) = fixture();
        let error = walk(&root, Path::new(r"none\deep")).expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
