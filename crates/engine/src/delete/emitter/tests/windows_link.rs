//! A directory link that leaves the destination, on Windows.

use std::fs;
use std::io;
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::Path;

use super::super::{DeleteFs, RealDeleteFs};

/// `file`, `link`, the empty directory `empty` and `full` with a file in it.
fn fill(directory: &Path) {
    fs::create_dir_all(directory.join("empty")).expect("empty");
    fs::create_dir_all(directory.join("full")).expect("full");
    fs::write(directory.join("full").join("deep"), "p").expect("deep");
    fs::write(directory.join("file"), "o").expect("file");
    symlink_file("file", directory.join("link")).expect("link");
}

/// Every method refuses an entry behind the link and removes the same entry in
/// a real directory. The emitter reaches some of them only in a race:
/// `remove_dir_all` when a doomed directory was gone while it was listed and is
/// back when it is removed.
///
/// upstream: syscall.c:3103-3177 `ds_descend()`.
#[test]
fn no_method_removes_an_entry_behind_a_link_that_leaves_the_destination() {
    type Method = fn(&RealDeleteFs, &Path) -> io::Result<()>;
    let methods: [(&str, Method, &str); 6] = [
        ("unlink_file", |fs, path| fs.unlink_file(path), "file"),
        ("unlink_symlink", |fs, path| fs.unlink_symlink(path), "link"),
        ("unlink_device", |fs, path| fs.unlink_device(path), "file"),
        ("unlink_special", |fs, path| fs.unlink_special(path), "file"),
        ("rmdir", |fs, path| fs.rmdir(path), "empty"),
        ("remove_dir_all", |fs, path| fs.remove_dir_all(path), "full"),
    ];
    for (name, method, entry) in methods {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest = temp.path().join("dest");
        let outside = temp.path().join("outside");
        fill(&dest.join("real"));
        fill(&outside);
        symlink_dir(r"..\outside", dest.join("sub")).expect("symlink");
        fast_io::confinement::set_entered_destination(&dest).expect("enter");
        let real = RealDeleteFs::default();

        let refused = method(&real, &dest.join("sub").join(entry));
        let removed = method(&real, &dest.join("real").join(entry));

        assert!(
            refused.as_ref().is_err_and(fast_io::is_symlink_refusal),
            "{name}: {refused:?}"
        );
        assert!(
            fs::symlink_metadata(outside.join(entry)).is_ok(),
            "{name} removed the entry outside"
        );
        assert!(removed.is_ok(), "{name}: {removed:?}");
        assert!(
            fs::symlink_metadata(dest.join("real").join(entry)).is_err(),
            "{name} left the entry inside"
        );
    }
}

/// A listed name that ends in a dot or a space is not its neighbour, which may
/// be in the source; also without an entered destination.
#[test]
fn a_listed_name_is_removed_and_its_neighbour_stays() {
    use fast_io::destination_at::{below, listed_entry};
    for entered in [true, false] {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).expect("dest");
        let verbatim = fs::canonicalize(&dest).expect("verbatim path");
        for name in ["g", "g.", "h", "h "] {
            fs::write(verbatim.join(name), name).expect(name);
        }
        for name in ["s", "s."] {
            fs::create_dir(verbatim.join(name)).expect(name);
            fs::write(verbatim.join(name).join("f"), name).expect(name);
        }
        if entered {
            fast_io::confinement::set_entered_destination(&dest).expect("enter");
        } else {
            fast_io::confinement::clear_entered_destination();
        }
        let real = RealDeleteFs::default();
        let path = |name: &str| {
            let path = listed_entry(&dest, name.as_ref()).expect(name);
            assert_eq!(below(&dest, &path), Some(Path::new(name)));
            path
        };
        real.unlink_file(&path("g.")).expect("g.");
        real.unlink_file(&path("h ")).expect("h ");
        real.remove_dir_all(&path("s.")).expect("s.");
        let mut left: Vec<_> = fs::read_dir(&dest)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["g", "h", "s"], "entered: {entered}");
        assert_eq!(fs::read(dest.join("s").join("f")).expect("f"), b"s");
    }
}
