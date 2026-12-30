// A shutdown signal stops a local copy before its next change.
//
// upstream: rsync.c:896 sig_int() gives the other processes 400 ms and then
// ends the run; io.c:619 handle_kill_signal() ends the generator and the
// receiver at their next I/O. Work already running may finish, nothing new
// starts. Every test raises the flag at one chosen record, so no timing is
// involved.

/// Raises the shutdown flag once, at the first record that matches.
struct SignalAt {
    action: LocalCopyAction,
    name: Option<&'static str>,
    fired: bool,
}

impl LocalCopyRecordHandler for SignalAt {
    fn handle(&mut self, record: LocalCopyRecord) {
        if !self.fired
            && record.action() == &self.action
            && self
                .name
                .is_none_or(|name| record.relative_path() == Path::new(name))
        {
            self.fired = true;
            fast_io::signal::mark_shutdown();
        }
    }
}

const COPIED: LocalCopyAction = LocalCopyAction::DataCopied;
const DELETED: LocalCopyAction = LocalCopyAction::EntryDeleted;

/// Runs `operands` until the record `action` (of `name`, if given) raises the
/// flag, and requires the run to end as interrupted. Returns the rows the
/// stopped run hands to its caller.
fn run_until(
    operands: Vec<OsString>,
    options: LocalCopyOptions,
    action: LocalCopyAction,
    name: Option<&'static str>,
) -> Vec<(LocalCopyAction, PathBuf)> {
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let mut handler = SignalAt {
        action,
        name,
        fired: false,
    };
    let result = plan.execute_with_options_and_handler(
        LocalCopyExecution::Apply,
        options,
        Some(&mut handler),
    );
    fast_io::signal::reset_shutdown_for_testing();
    assert!(handler.fired, "the fixture must reach the chosen record");
    let mut error = result.expect_err("an interrupted run must fail");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::Interrupted),
        "{error:?}"
    );
    assert_eq!(error.exit_code(), 20);
    let report = error
        .take_completed_report()
        .expect("the rows of what was done");
    report
        .records()
        .iter()
        .map(|record| {
            (
                record.action().clone(),
                record.relative_path().to_path_buf(),
            )
        })
        .collect()
}

/// `src/` and `dst` below one temporary directory, filled with `files`.
struct StopFixture {
    temp: tempfile::TempDir,
}

impl StopFixture {
    fn new(src: &[&str], dst: &[&str]) -> Self {
        let fixture = Self {
            temp: tempdir().expect("tempdir"),
        };
        fs::create_dir(fixture.src("")).expect("mkdir src");
        fs::create_dir(fixture.dst("")).expect("mkdir dst");
        for (root, names) in [("src", src), ("dst", dst)] {
            for name in names {
                let path = fixture.temp.path().join(root).join(name);
                fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
                fs::write(path, format!("{root} {name}")).expect("write");
            }
        }
        fixture
    }

    fn src(&self, name: &str) -> PathBuf {
        self.temp.path().join("src").join(name)
    }

    fn dst(&self, name: &str) -> PathBuf {
        self.temp.path().join("dst").join(name)
    }

    fn operands(&self) -> Vec<OsString> {
        let mut source = self.temp.path().join("src").into_os_string();
        source.push(std::path::MAIN_SEPARATOR.to_string());
        vec![source, self.temp.path().join("dst").into_os_string()]
    }

    /// The names still below `dst`, sorted, directories left out.
    fn left(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, names: &mut Vec<String>) {
            for entry in fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    walk(root, &path, names);
                } else {
                    let name = path.strip_prefix(root).expect("below root");
                    names.push(name.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let root = self.dst("");
        let mut names = Vec::new();
        walk(&root, &root, &mut names);
        names.sort();
        names
    }
}

fn recursive() -> LocalCopyOptions {
    LocalCopyOptions::default().recursive(true)
}

/// The file whose data is complete lands; the next file, directory, or
/// replacement of a file by a directory does not start.
#[test]
fn a_signal_stops_the_walk_before_the_next_entry() {
    let fixture = StopFixture::new(&["a", "b", "sub/c"], &[]);
    run_until(fixture.operands(), recursive(), COPIED, Some("a"));
    assert_eq!(fixture.left(), ["a"]);
    assert!(!fixture.dst("sub").exists());

    let fixture = StopFixture::new(&["a", "sub/c"], &["sub"]);
    run_until(fixture.operands(), recursive(), COPIED, Some("a"));
    assert_eq!(fixture.left(), ["a", "sub"], "the old file must stay");
}

#[test]
fn a_signal_stops_before_the_next_operand() {
    let fixture = StopFixture::new(&["a", "b"], &[]);
    let operands = vec![
        fixture.src("a").into_os_string(),
        fixture.src("b").into_os_string(),
        fixture.dst("").into_os_string(),
    ];
    run_until(operands, LocalCopyOptions::default(), COPIED, Some("a"));
    assert_eq!(fixture.left(), ["a"]);
}

/// --delete-before: the first directory's deletions are done, the second
/// directory keeps its extra file and no file is copied.
#[test]
fn a_signal_stops_delete_before() {
    let fixture = StopFixture::new(&["a/new", "b/new"], &["a/old", "b/old"]);
    let options = recursive().delete(true).delete_before(true);
    run_until(fixture.operands(), options, DELETED, None);
    assert_eq!(fixture.left(), ["b/old"]);
}

#[test]
fn a_signal_stops_delete_during() {
    let fixture = StopFixture::new(&["a/new", "b/new"], &["a/old", "b/old"]);
    run_until(fixture.operands(), recursive().delete(true), DELETED, None);
    assert_eq!(fixture.left(), ["b/old"]);
}

/// The late passes run after every file is in place, so only extras stay.
#[test]
fn a_signal_stops_the_late_delete_passes() {
    for options in [
        recursive().delete(true).delete_after(true),
        recursive().delete(true).delete_delay(true),
    ] {
        let fixture = StopFixture::new(&["a/new", "b/new"], &["a/old", "b/old"]);
        run_until(fixture.operands(), options, DELETED, None);
        let left = fixture.left();
        assert_eq!(left.len(), 3, "one extra file must stay: {left:?}");
        assert!(left.contains(&"a/new".to_owned()) && left.contains(&"b/new".to_owned()));
    }
}

/// A late pass must not start at all when the last file raised the flag.
#[test]
fn a_signal_at_the_last_file_starts_no_late_delete_pass() {
    for options in [
        recursive().delete(true).delete_after(true),
        recursive().delete(true).delete_delay(true),
    ] {
        let fixture = StopFixture::new(&["new"], &["old"]);
        run_until(fixture.operands(), options, COPIED, Some("new"));
        assert_eq!(fixture.left(), ["new", "old"]);
    }
}

/// --max-delete removes one entry at a time, so the stop falls between two
/// entries of one directory.
#[test]
fn a_signal_stops_a_capped_pass_between_two_entries() {
    let fixture = StopFixture::new(&["keep"], &["x1", "x2", "x3"]);
    let options = recursive().delete(true).max_deletions(Some(10));
    run_until(fixture.operands(), options, DELETED, None);
    assert_eq!(fixture.left().len(), 2, "{:?}", fixture.left());
}

/// With --backup an entry that is not deleted keeps its name and gets no
/// backup.
#[test]
fn a_signal_makes_no_backup_of_an_entry_it_keeps() {
    let fixture = StopFixture::new(&["a/new", "b/new"], &["a/old", "b/old"]);
    let options = recursive().delete(true).backup(true);
    run_until(fixture.operands(), options, DELETED, None);
    assert_eq!(fixture.left(), ["a/old~", "b/old"]);
}

/// The rows of a stopped run name what was done and nothing else.
///
/// upstream: log.c:545 rwrite() prints each row when its change is made.
#[test]
fn a_stopped_run_reports_exactly_what_it_did() {
    let fixture = StopFixture::new(&["a/new", "b/new"], &["a/old", "b/old"]);
    let options = recursive().delete(true).collect_events(true);
    let rows = run_until(fixture.operands(), options, DELETED, None);
    let deleted: Vec<_> = rows
        .iter()
        .filter(|(action, _)| *action == DELETED)
        .map(|(_, path)| path.as_path())
        .collect();
    assert_eq!(deleted, [Path::new("a").join("old")]);
    assert!(rows.iter().all(|(action, _)| *action != COPIED), "{rows:?}");
}

/// upstream: receiver.c:746 handle_delayed_updates() - the files a stop
/// leaves behind stay in the staging directory, complete.
#[test]
fn a_signal_leaves_delayed_updates_staged() {
    let fixture = StopFixture::new(&["a", "b"], &["a"]);
    let options = recursive().delay_updates(true);
    run_until(fixture.operands(), options, COPIED, Some("b"));
    assert_eq!(fixture.left(), [".~tmp~/a", ".~tmp~/b", "a"]);
    assert_eq!(fs::read(fixture.dst("a")).expect("read"), b"dst a");
    assert_eq!(fs::read(fixture.dst(".~tmp~/a")).expect("read"), b"src a");
}

/// Two file operands reach the renames without a directory walk.
#[test]
fn a_signal_renames_no_delayed_update_of_file_operands() {
    let fixture = StopFixture::new(&["a", "b"], &[]);
    let operands = vec![
        fixture.src("a").into_os_string(),
        fixture.src("b").into_os_string(),
        fixture.dst("").into_os_string(),
    ];
    let options = LocalCopyOptions::default().delay_updates(true);
    run_until(operands, options, COPIED, Some("b"));
    assert_eq!(fixture.left(), [".~tmp~/a", ".~tmp~/b"]);
}

/// upstream: sender.c:410 successful_send() runs only for a file the receiver
/// confirmed, and a stopped sender confirms nothing.
#[test]
fn a_signal_removes_no_source_file() {
    let fixture = StopFixture::new(&["a", "b"], &[]);
    let options = recursive().remove_source_files(true);
    run_until(fixture.operands(), options, COPIED, Some("a"));
    assert!(fixture.src("a").exists());
    assert!(fixture.src("b").exists());
}

#[cfg(unix)]
#[test]
fn a_signal_creates_no_further_hard_link() {
    let fixture = StopFixture::new(&["a"], &[]);
    fs::hard_link(fixture.src("a"), fixture.src("b")).expect("link");
    let options = recursive().hard_links(true);
    run_until(fixture.operands(), options, COPIED, Some("a"));
    assert_eq!(fixture.left(), ["a"]);
}

/// The names that wait for a delayed rename are linked one by one too.
#[cfg(unix)]
#[test]
fn a_signal_stops_the_links_after_the_delayed_renames() {
    let fixture = StopFixture::new(&["a"], &[]);
    for name in ["b", "c"] {
        fs::hard_link(fixture.src("a"), fixture.src(name)).expect("link");
    }
    let options = recursive().hard_links(true).delay_updates(true);
    run_until(
        fixture.operands(),
        options,
        LocalCopyAction::HardLink,
        Some("b"),
    );
    assert_eq!(fixture.left(), ["a", "b"]);
}

const OLD_TIME: FileTime = FileTime::from_unix_time(1_000_000_000, 0);

fn has_old_time(path: &Path) -> bool {
    let metadata = fs::metadata(path).expect("stat");
    FileTime::from_last_modification_time(&metadata) == OLD_TIME
}

/// upstream: generator.c:3055 touch_up_dirs() is the generator's last step, so
/// a stopped run leaves the directory times of the changes it made.
#[test]
fn a_signal_sets_no_directory_time() {
    let fixture = StopFixture::new(&["d/a"], &[]);
    set_file_mtime(fixture.src("d"), OLD_TIME).expect("backdate");
    let options = recursive().times(true);
    run_until(fixture.operands(), options, COPIED, Some("d/a"));
    assert!(fixture.dst("d/a").exists());
    assert!(!has_old_time(&fixture.dst("d")));
}

/// The deletion moved the directory's time after the walk had set it; the
/// repair pass must not run any more.
#[test]
fn a_signal_in_a_late_delete_pass_repairs_no_directory_time() {
    let fixture = StopFixture::new(&["d/a"], &["d/old"]);
    set_file_mtime(fixture.src("d"), OLD_TIME).expect("backdate");
    let options = recursive().times(true).delete(true).delete_delay(true);
    run_until(fixture.operands(), options, DELETED, None);
    assert_eq!(fixture.left(), ["d/a"]);
    assert!(!has_old_time(&fixture.dst("d")));
}

#[test]
fn a_signal_stamps_no_implied_directory() {
    let fixture = StopFixture::new(&["p/a"], &[]);
    set_file_mtime(fixture.src("p"), OLD_TIME).expect("backdate");
    let mut operand = fixture.src("").into_os_string();
    operand.push("./p/a");
    let options = LocalCopyOptions::default().relative_paths(true).times(true);
    let name = if cfg!(windows) { "p\\a" } else { "p/a" };
    run_until(
        vec![operand, fixture.dst("").into_os_string()],
        options,
        COPIED,
        Some(name),
    );
    assert!(fixture.dst("p/a").exists());
    assert!(!has_old_time(&fixture.dst("p")));
}

/// Raises the flag between the backup of `name` and the copy of its data, and
/// requires the run to end as interrupted.
fn run_until_copy_of(name: &'static str, operands: Vec<OsString>, options: LocalCopyOptions) {
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let result = with_content_copy_hook(
        move |destination| {
            if destination.file_name() == Some(OsStr::new(name)) {
                fast_io::signal::mark_shutdown();
            }
        },
        || plan.execute_with_options_and_handler(LocalCopyExecution::Apply, options, None),
    );
    fast_io::signal::reset_shutdown_for_testing();
    let error = result.expect_err("an interrupted run must fail");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::Interrupted),
        "{error:?}"
    );
}

/// The backup has replaced the older one, so the file it was made for lands
/// and the run stops before the next file. Goes with #9077.
///
/// upstream: rsync.c:956-962 finish_transfer() makes the backup after the copy.
#[test]
fn a_signal_after_the_backup_lets_that_file_land() {
    let fixture = StopFixture::new(&["a", "b"], &["a", "a~", "b"]);
    for name in ["a", "b"] {
        set_file_mtime(fixture.dst(name), OLD_TIME).expect("backdate");
    }
    run_until_copy_of("a", fixture.operands(), recursive().backup(true));
    assert_eq!(fixture.left(), ["a", "a~", "b"]);
    assert_eq!(fs::read(fixture.dst("a")).expect("read"), b"src a");
    assert_eq!(fs::read(fixture.dst("a~")).expect("read"), b"dst a");
    assert_eq!(fs::read(fixture.dst("b")).expect("read"), b"dst b");
}

/// --backup alone does not keep the copy going: a new file has no backup. The
/// temporary directory keeps the clone tiers out, which copy in one step.
#[test]
fn a_signal_stops_the_copy_of_a_new_file_under_backup() {
    let fixture = StopFixture::new(&["a"], &[]);
    let staging = fixture.temp.path().join("staging");
    fs::create_dir(&staging).expect("mkdir staging");
    let options = recursive().backup(true).with_temp_directory(Some(staging));
    run_until_copy_of("a", fixture.operands(), options);
    assert!(fixture.left().is_empty(), "{:?}", fixture.left());
}

/// A backup that was asked for but not made does not keep the copy going.
#[test]
fn a_signal_stops_the_copy_when_no_backup_was_made() {
    let fixture = StopFixture::new(&["a"], &["a", "a~"]);
    set_file_mtime(fixture.dst("a"), OLD_TIME).expect("backdate");
    with_hard_link_override(
        |_, _| Err(io::Error::from(io::ErrorKind::NotFound)),
        || run_until_copy_of("a", fixture.operands(), recursive().backup(true)),
    );
    assert_eq!(fs::read(fixture.dst("a")).expect("read"), b"dst a");
    assert_eq!(fs::read(fixture.dst("a~")).expect("read"), b"dst a~");
}
