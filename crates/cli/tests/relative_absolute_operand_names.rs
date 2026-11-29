//! Under `--relative` an absolute operand keeps its leading slash in every
//! name the sender prints.
//!
//! Without a `/./` pivot the whole cleaned operand is the name sent
//! (`flist.c:2887-2888`, `fn = fbuf`), so `-R /a/src/` sends `/a/src`. The
//! sender sorts its list without stripping the root (`flist.c:3070`
//! `flist_sort_and_clean(flist, 0)`), while the receiver strips it
//! (`flist.c:3316-3319` `flist_sort_and_clean(flist, relative_paths)`). In a
//! local copy the client is the sender and the generator hands every itemized
//! entry back to it (`generator.c:625-630`), so the `-i` rows, the `-v` names
//! and `--out-format` `%n` read `/a/src/f` while the files land in
//! `dst/a/src/f`. `%f` drops one leading slash (`log.c:747-748`), and the
//! lines the generator prints itself - `deleting` and `is uptodate` - use the
//! stripped name.
//!
//! The expectations below were captured from a rsync 3.5.2 local copy of this
//! layout, with `/tmp/fan-XXXXXX` standing in for `<root>`:
//!
//! | invocation                                   | line                              |
//! |----------------------------------------------|-----------------------------------|
//! | `-aiR <root>/src/ dst/`                      | `cd+++++++++ /tmp/`               |
//! | `-aiR <root>/src/ dst/`                      | `>f+++++++++ <root>/src/sub/f`    |
//! | `-avR <root>/src/ dst/`                      | `<root>/src/sub/f`                |
//! | `-aR --out-format='%n\|%f' <root>/src/ dst/` | `<root>/src/sub/f\|` + no slash   |
//! | `-aiR --delete <root>/src/ dst/`             | `*deleting   ` + no slash         |
//! | `-avvR <root>/src/ dst/` (synced)            | no slash + ` is uptodate`         |
//! | `-aiR <root>/./src/ dst/`                    | `cd+++++++++ src/`                |

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

/// Creates `<root>/src/sub/f` and an empty `<root>/dst`, and returns the temp
/// dir with its canonical path, so the operand names no symlink. The
/// destination exists up front so no `created directory` line joins the rows.
fn source_tree() -> (TempDir, PathBuf) {
    let (tmp, root) = test_support::create_canonical_tempdir();
    fs::create_dir_all(root.join("src/sub")).expect("source tree");
    fs::write(root.join("src/sub/f"), b"hi\n").expect("leaf file");
    fs::create_dir(root.join("dst")).expect("destination root");
    (tmp, root)
}

/// Runs `oc-rsync <args> <source> <root>/dst/` and returns its stdout.
fn run_to_dst(root: &Path, args: &[&str], source: &str) -> String {
    let output = Command::new(oc_rsync_bin())
        .args(args)
        .arg(source)
        .arg(format!("{}/dst/", root.display()))
        .output()
        .expect("spawn oc-rsync");
    assert!(
        output.status.success(),
        "oc-rsync {args:?} {source} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("stdout is utf-8")
}

/// The absolute operand `<root>/src/`, as given on the command line.
fn absolute_operand(root: &Path) -> String {
    format!("{}/src/", root.display())
}

/// `<root>` without its leading slash: the receiver's form of the name, and
/// the path the tree lands at below `dst/`.
fn stripped(root: &Path) -> String {
    root.display()
        .to_string()
        .trim_start_matches('/')
        .to_owned()
}

/// Every `-i` row carries the leading slash: one `cd` row per implied parent
/// from `/` down, then the operand and its contents.
#[test]
fn itemize_rows_keep_the_leading_slash() {
    let (_tmp, root) = source_tree();
    let stdout = run_to_dst(&root, &["-aiR"], &absolute_operand(&root));

    let mut expected = Vec::new();
    let mut ancestor = String::new();
    for component in stripped(&root).split('/') {
        ancestor.push('/');
        ancestor.push_str(component);
        expected.push(format!("cd+++++++++ {ancestor}/"));
    }
    expected.push(format!("cd+++++++++ {}/src/", root.display()));
    expected.push(format!("cd+++++++++ {}/src/sub/", root.display()));
    expected.push(format!(">f+++++++++ {}/src/sub/f", root.display()));

    let rows: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        rows, expected,
        "rsync 3.5.2 itemizes the sender's rooted names: {stdout}"
    );
}

/// The slash is display only: the tree lands below `dst/` at the stripped
/// path, never at the absolute one.
#[test]
fn the_destination_path_is_unchanged() {
    let (_tmp, root) = source_tree();
    run_to_dst(&root, &["-aiR"], &absolute_operand(&root));

    let landed = root.join("dst").join(stripped(&root)).join("src/sub/f");
    assert_eq!(
        fs::read(&landed).expect("copied leaf"),
        b"hi\n",
        "the leaf must land at {}",
        landed.display()
    );
}

/// The `-v` name lines are the same sender names.
#[test]
fn verbose_names_keep_the_leading_slash() {
    let (_tmp, root) = source_tree();
    let stdout = run_to_dst(&root, &["-avR"], &absolute_operand(&root));

    for name in ["/src/", "/src/sub/", "/src/sub/f"] {
        let line = format!("{}{name}", root.display());
        assert!(
            stdout.lines().any(|row| row == line),
            "rsync 3.5.2 lists `{line}`: {stdout}"
        );
    }
}

/// `%n` is the sender's name; `%f` drops one leading slash (`log.c:747-748`).
#[test]
fn out_format_name_keeps_the_slash_and_full_path_drops_it() {
    let (_tmp, root) = source_tree();
    let stdout = run_to_dst(
        &root,
        &["-aR", "--out-format=%n|%f"],
        &absolute_operand(&root),
    );

    let line = format!("{}/src/sub/f|{}/src/sub/f", root.display(), stripped(&root));
    assert!(
        stdout.lines().any(|row| row == line),
        "rsync 3.5.2 prints `{line}`: {stdout}"
    );
}

/// The generator logs a deletion from its own list, whose root was stripped
/// (`flist.c:3316-3319`), so `*deleting` shows no leading slash even though
/// the rows around it do.
#[test]
fn deletions_keep_the_stripped_name() {
    let (_tmp, root) = source_tree();
    let operand = absolute_operand(&root);
    run_to_dst(&root, &["-aR"], &operand);
    let extra = root.join("dst").join(stripped(&root)).join("src/extra");
    fs::write(&extra, b"extra\n").expect("extraneous file");

    let stdout = run_to_dst(&root, &["-aiR", "--delete"], &operand);

    let line = format!("*deleting   {}/src/extra", stripped(&root));
    assert!(
        stdout.lines().any(|row| row == line),
        "rsync 3.5.2 prints `{line}`: {stdout}"
    );
}

/// NON-VACUITY: a `/./` pivot moves the name past the marker
/// (`flist.c:2874-2884`), so the same absolute operand prints unrooted names.
/// Without this cell the tests above would also pass if every `-R` name
/// gained a slash.
#[test]
fn a_pivoted_absolute_operand_prints_unrooted_names() {
    let (_tmp, root) = source_tree();
    let stdout = run_to_dst(&root, &["-aiR"], &format!("{}/./src/", root.display()));

    let rows: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        rows,
        [
            "cd+++++++++ src/",
            "cd+++++++++ src/sub/",
            ">f+++++++++ src/sub/f"
        ],
        "a `/./` pivot leaves the names unrooted: {stdout}"
    );
}
