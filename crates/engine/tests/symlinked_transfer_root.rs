//! A destination operand that is a symlink to a directory.
//!
//! The transfer root is the directory the link leads to: the link stays, the
//! files land behind it, and mode, time and deletions are judged there. On
//! Unix the root is normally pinned to that directory; `--insecure-links`
//! enters it without a pin, and Windows has none, so its path keeps naming the
//! symlink. A symlink below the root is an ordinary obstacle.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/main.c:753` - `do_stat(dest_path)` follows the link.
//! - `rsync-3.5.2/main.c:775-781` - `change_dir()` enters the directory.

use engine::local_copy::{
    LocalCopyError, LocalCopyExecution, LocalCopyOptions, LocalCopyPlan, LocalCopyReport,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::{TempDir, tempdir};

struct Fixture {
    temp: TempDir,
    src: PathBuf,
    real: PathBuf,
    dest: PathBuf,
}

/// `dest -> real`, entered without a pin on every platform.
fn fixture() -> Fixture {
    #[cfg(unix)]
    {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};
        install_local_session(LocalInsecureLinks::from_local_flag(true), None);
    }
    let temp = tempdir().expect("tempdir");
    let [src, real, dest] = ["src", "real", "dest"].map(|name| temp.path().join(name));
    for dir in [src.join("sub"), real.join("gone")] {
        fs::create_dir_all(dir).expect("create tree");
    }
    for (path, contents) in [
        (src.join("f"), "new"),
        (src.join("sub/g"), "g"),
        (real.join("f"), "older"),
        (real.join("keep"), "keep"),
        (real.join("gone/x"), "x"),
    ] {
        fs::write(path, contents).expect("write file");
    }
    link_directory("real", &dest);
    Fixture {
        temp,
        src,
        real,
        dest,
    }
}

fn link_directory(target: &str, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).expect("symlink");
}

/// `src/`, which copies the contents of `src` into the root.
fn contents_of(dir: &Path) -> OsString {
    dir.join("").into_os_string()
}

fn try_copy(
    dest: &Path,
    sources: &[OsString],
    options: LocalCopyOptions,
) -> Result<LocalCopyReport, LocalCopyError> {
    let mut operands = sources.to_vec();
    operands.push(dest.into());
    LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_report(LocalCopyExecution::Apply, options.collect_events(true))
}

/// Every file below `dir` with its contents, and every directory.
fn tree(dir: &Path) -> BTreeMap<String, Option<String>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).expect("list") {
        let entry = entry.expect("entry");
        let name = entry.file_name().into_string().expect("name");
        if entry.file_type().expect("type").is_dir() {
            for (below, contents) in tree(&entry.path()) {
                found.insert(format!("{name}/{below}"), contents);
            }
            found.insert(name, None);
        } else {
            let contents = fs::read_to_string(entry.path()).expect("read");
            found.insert(name, Some(contents));
        }
    }
    found
}

fn expected(files: &[(&str, &str)], directories: &[&str]) -> BTreeMap<String, Option<String>> {
    let files = files
        .iter()
        .map(|(n, c)| (n.to_string(), Some(c.to_string())));
    let directories = directories.iter().map(|name| (name.to_string(), None));
    files.chain(directories).collect()
}

/// What became of the link, if it is not as it was, or what appeared beside it.
fn link_problem(fx: &Fixture) -> Option<String> {
    let target = fs::read_link(&fx.dest);
    let mut beside: Vec<_> = fs::read_dir(fx.temp.path())
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    beside.sort();
    let kept = target.as_deref().is_ok_and(|to| to == Path::new("real"));
    (!kept || beside != ["dest", "real", "src"])
        .then(|| format!("the link reads {target:?}, beside it {beside:?}"))
}

/// Every way to put a file or directory in place, with the link as the root.
///
/// Each case runs, and one message names all that failed: a Windows job that
/// stops at the first failing test still reports every place that treats the
/// link as an obstacle or refuses it.
#[test]
fn every_kind_of_write_lands_behind_the_link() {
    let base = || LocalCopyOptions::default().recursive(true);
    let written = [("f", "new"), ("n", "n"), ("sub/g", "g")];
    let kept = [("keep", "keep"), ("gone/x", "x")];
    let all = [&written[..], &kept[..]].concat();
    let backed_up = [&all[..], &[("f~", "older")]].concat();
    let linked = [&all[..], &[("h", "new")]].concat();
    let (both, only) = (&["sub", "gone"][..], &["sub"][..]);
    let mut failures = Vec::new();
    for (case, options, files, directories) in [
        ("-r", base(), &all[..], both),
        ("-rtp", base().times(true).permissions(true), &all, both),
        ("-rK", base().keep_dirlinks(true), &all, both),
        ("--inplace", base().inplace(true), &all, both),
        ("--no-whole-file", base().whole_file(false), &all, both),
        ("--backup", base().backup(true), &backed_up, both),
        ("--partial", base().partial(true), &all, both),
        ("--delay-updates", base().delay_updates(true), &all, both),
        (
            "--partial-dir",
            base().partial(true).with_partial_directory(Some(".pd")),
            &all,
            both,
        ),
        ("--temp-dir", base(), &all, both),
        ("-H", base().hard_links(true), &linked, both),
        ("--delete", base().delete(true), &written, only),
        ("-r to dest/", base(), &all, both),
        ("-r to dest/.", base(), &all, both),
        ("--inplace to dest/", base().inplace(true), &all, both),
        ("--delete to dest/", base().delete(true), &written, only),
        (
            "--delete-before",
            base().delete_before(true),
            &written,
            only,
        ),
        ("--delete-after", base().delete_after(true), &written, only),
        ("--delete-delay", base().delete_delay(true), &written, only),
    ] {
        let fx = fixture();
        fs::write(fx.src.join("n"), "n").expect("a new file");
        if case == "-H" {
            fs::hard_link(fx.src.join("f"), fx.src.join("h")).expect("hard link");
        }
        let staging = tempdir().expect("staging");
        let options = if case == "--temp-dir" {
            options.with_temp_directory(Some(staging.path()))
        } else {
            options
        };

        let dest = match case.rsplit_once(" to dest") {
            Some((_, "/.")) => fx.dest.join("."),
            Some(_) => fx.dest.join(""),
            None => fx.dest.clone(),
        };

        match try_copy(&dest, &[contents_of(&fx.src)], options) {
            Err(error) => failures.push(format!("{case}: {error}")),
            Ok(report) if report.destination_root() != fx.dest => {
                failures.push(format!("{case}: root {:?}", report.destination_root()));
            }
            Ok(_) => {}
        }
        let (found, wanted) = (tree(&fx.real), expected(files, directories));
        if found != wanted {
            failures.push(format!("{case}: {found:?} is not {wanted:?}"));
        }
        if let Some(problem) = link_problem(&fx) {
            failures.push(format!("{case}: {problem}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(unix)]
mod attributes {
    use super::*;
    use engine::local_copy::LocalCopyAction;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    fn copy(fx: &Fixture, sources: &[OsString], options: LocalCopyOptions) -> LocalCopyReport {
        try_copy(&fx.dest, sources, options).expect("copy")
    }

    fn assert_link_kept(fx: &Fixture, case: &str) {
        assert_eq!(link_problem(fx), None, "{case}");
    }

    fn stamp(dir: &Path, mode: u32, hours: u64) {
        let time = SystemTime::UNIX_EPOCH + Duration::from_hours(hours);
        let time = filetime::FileTime::from_system_time(time);
        ::test_support::file_times::set_file_mtime(dir, time).expect("set time");
        chmod(dir, mode);
    }

    fn chmod(dir: &Path, mode: u32) {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("stat").permissions().mode() & 0o7777
    }

    fn mtime(path: &Path) -> SystemTime {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .expect("mtime")
    }

    fn archive() -> LocalCopyOptions {
        LocalCopyOptions::default()
            .recursive(true)
            .times(true)
            .permissions(true)
    }

    /// A root without owner write is kept writable until the last deletion.
    /// The link's own mode, 0777, must not hide that it is needed.
    #[test]
    fn a_read_only_root_is_writable_until_the_run_ends() {
        let fx = fixture();
        stamp(&fx.src, 0o555, 271_752);
        chmod(&fx.real, 0o755);
        copy(&fx, &[contents_of(&fx.src)], archive().delete_after(true));
        let (left, left_mode) = (tree(&fx.real), mode(&fx.real));
        let same_time = mtime(&fx.real) == mtime(&fx.src);
        for dir in [&fx.src, &fx.real] {
            chmod(dir, 0o755);
        }
        assert_eq!(left, expected(&[("f", "new"), ("sub/g", "g")], &["sub"]));
        assert_eq!(left_mode, 0o555);
        assert!(same_time, "the root has the source's time");
        assert_link_kept(&fx, "0555");
    }

    /// `--chmod=D644` takes the search permission from the root, so nothing
    /// below it can be written (generator.c:1932-1949). root is not locked out.
    #[test]
    fn a_root_that_loses_its_search_permission_receives_nothing() {
        let fx = fixture();
        let chmod_644 = ::metadata::ChmodModifiers::parse("D644").expect("modifiers");
        let operands = [contents_of(&fx.src), fx.dest.clone().into_os_string()];
        let outcome = LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(
                LocalCopyExecution::Apply,
                archive().with_chmod(Some(chmod_644)),
            );
        let as_root = rustix::process::geteuid().is_root();
        let left_mode = mode(&fx.real);
        chmod(&fx.real, 0o755);
        assert_eq!(outcome.is_ok(), as_root, "{outcome:?}");
        assert_eq!(left_mode, 0o644);
        let contents = if as_root { "new" } else { "older" };
        assert_eq!(tree(&fx.real)["f"].as_deref(), Some(contents));
        assert_link_kept(&fx, "--chmod=D644");
    }

    /// `src/././sub` sends `.` with the attributes of `src`.
    #[test]
    fn a_relative_root_takes_the_attributes_of_its_source() {
        let fx = fixture();
        stamp(&fx.src, 0o750, 271_752);
        chmod(&fx.real, 0o755);
        let mut operand = contents_of(&fx.src);
        operand.push("././sub");
        copy(&fx, &[operand], archive().relative_paths(true));
        assert_eq!(mode(&fx.real), 0o750);
        assert_eq!(mtime(&fx.real), mtime(&fx.src));
        assert_eq!(tree(&fx.real)["sub/g"].as_deref(), Some("g"));
        assert_link_kept(&fx, "-R");
    }

    /// The row for `.` compares the source with the directory, not with the
    /// link, so an equal pair reports no change.
    #[test]
    fn an_unchanged_root_reports_no_change() {
        for case in ["two sources", "-R"] {
            let fx = fixture();
            let other = fx.src.join("sub");
            for dir in [&fx.src, &fx.real] {
                stamp(dir, 0o750, 271_752);
            }
            let (sources, relative) = if case == "-R" {
                let mut operand = contents_of(&fx.src);
                operand.push("././sub");
                (vec![operand], true)
            } else {
                (vec![contents_of(&fx.src), contents_of(&other)], false)
            };
            let report = copy(&fx, &sources, archive().relative_paths(relative));
            let root = report
                .records()
                .iter()
                .find(|record| record.relative_path() == Path::new("."))
                .unwrap_or_else(|| panic!("{case}: no row for the root"));
            assert_eq!(root.action(), &LocalCopyAction::MetadataReused, "{case}");
            assert!(!root.change_set().has_any_change(), "{case}: {root:?}");
        }
    }

    /// Only the root is followed: below it a symlink in the way of a directory
    /// is replaced, and `--keep-dirlinks` alone keeps it.
    #[test]
    fn a_link_below_the_root_is_followed_only_with_keep_dirlinks() {
        for keep in [false, true] {
            let fx = fixture();
            let elsewhere = fx.real.join("elsewhere");
            fs::create_dir(&elsewhere).expect("create elsewhere");
            link_directory("elsewhere", &fx.real.join("sub"));
            fs::create_dir(fx.src.join("empty")).expect("create empty");
            link_directory("elsewhere", &fx.real.join("empty"));
            let options = LocalCopyOptions::default().recursive(true);
            copy(&fx, &[contents_of(&fx.src)], options.keep_dirlinks(keep));
            for name in ["sub", "empty"] {
                let link = fs::symlink_metadata(fx.real.join(name)).expect("lstat");
                assert_eq!(link.is_symlink(), keep, "{name}, --keep-dirlinks={keep}");
            }
            assert_eq!(elsewhere.join("g").exists(), keep, "--keep-dirlinks={keep}");
            assert_link_kept(&fx, "a link below the root");
        }
    }
}
