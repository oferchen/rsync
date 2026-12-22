// `--delete` with a source entry that is listed but not transferred.
//
// A symlink without `--links`, a FIFO or socket without `--specials` and a
// device without `--devices` are in upstream's file list. The generator only
// prints `skipping non-regular file` for them (generator.c:2150-2156), and
// delete_in_dir() matches the destination's names against that list whatever
// the type (generator.c:378-381). So the name protects what the destination
// holds under it. Dropping the name from the keep list deletes user data that
// nothing in the run replaces.

/// Creates one source entry at the given path.
#[cfg(unix)]
type MakeEntry = fn(&Path);

/// A source `src` with a regular file `n` and the skipped entry `b` made by
/// `make_entry`, and a destination that holds something else named `b` plus
/// the extraneous file `gone`, which shows that the sweep ran.
#[cfg(unix)]
struct SkippedNameFixture {
    temp: tempfile::TempDir,
    dest: PathBuf,
    kept: PathBuf,
}

#[cfg(unix)]
impl SkippedNameFixture {
    fn new(make_entry: MakeEntry, dest_is_dir: bool) -> Self {
        let temp = create_tempdir();
        let source = temp.path().join("src");
        let dest = temp.path().join("dst");
        fs::create_dir(&source).expect("create source");
        fs::create_dir(&dest).expect("create dest");
        fs::write(source.join("n"), b"new").expect("write source file");
        make_entry(&source.join("b"));

        fs::write(dest.join("gone"), b"extraneous").expect("write extraneous file");
        let kept = if dest_is_dir {
            fs::create_dir(dest.join("b")).expect("create dest directory");
            dest.join("b/old")
        } else {
            dest.join("b")
        };
        fs::write(&kept, b"user data").expect("write user data");
        Self { temp, dest, kept }
    }

    fn run(
        &self,
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
    ) -> Result<LocalCopyReport, LocalCopyError> {
        let mut source = self.temp.path().join("src").into_os_string();
        source.push("/");
        LocalCopyPlan::from_operands(&[source, self.dest.clone().into_os_string()])
            .expect("plan")
            .execute_with_report(mode, options.collect_events(true))
    }

    #[track_caller]
    fn assert_only_extraneous_deleted(&self, label: &str) {
        assert_eq!(
            fs::read(&self.kept).ok().as_deref(),
            Some(b"user data".as_slice()),
            "{label}: the skipped source name must protect the destination's entry"
        );
        assert!(
            !self.dest.join("gone").exists(),
            "{label}: the delete sweep must still run"
        );
        assert_eq!(
            fs::read(self.dest.join("n")).expect("read copied file"),
            b"new",
            "{label}"
        );
    }
}

/// The source entries a plain recursive copy lists and skips.
#[cfg(unix)]
const SKIPPED_ENTRIES: [(&str, MakeEntry); 4] = [
    ("dangling symlink", |path| {
        std::os::unix::fs::symlink("nowhere", path).expect("create symlink");
    }),
    ("symlink to a directory", |path| {
        std::os::unix::fs::symlink("..", path).expect("create symlink");
    }),
    ("fifo", |path| {
        mkfifo_for_tests(path, 0o600).expect("mkfifo");
    }),
    ("socket", |path| {
        std::os::unix::net::UnixListener::bind(path).expect("bind socket");
    }),
];

#[cfg(unix)]
#[test]
fn delete_keeps_the_entry_named_like_a_skipped_source_entry() {
    let timings: [(&str, LocalCopyOptions); 5] = [
        ("during", LocalCopyOptions::default().delete_during()),
        ("before", LocalCopyOptions::default().delete_before(true)),
        ("delay", LocalCopyOptions::default().delete_delay(true)),
        ("after", LocalCopyOptions::default().delete_after(true)),
        (
            "during with backup",
            LocalCopyOptions::default().delete_during().backup(true),
        ),
    ];
    for (kind, make_entry) in SKIPPED_ENTRIES {
        for dest_is_dir in [false, true] {
            for (timing, options) in &timings {
                let label = format!("{kind}, directory {dest_is_dir}, {timing}");
                let fixture = SkippedNameFixture::new(make_entry, dest_is_dir);
                let report = fixture
                    .run(LocalCopyExecution::Apply, options.clone())
                    .unwrap_or_else(|error| panic!("{label}: {error}"));
                fixture.assert_only_extraneous_deleted(&label);
                assert_eq!(report.summary().items_deleted(), 1, "{label}");
            }
        }
    }
}

/// A protected name is not a deletion, so it must not use up `--max-delete`:
/// upstream exits 0, not 25, when nothing else is extraneous.
#[cfg(unix)]
#[test]
fn max_delete_zero_succeeds_when_only_a_skipped_name_is_in_the_way() {
    for (kind, make_entry) in SKIPPED_ENTRIES {
        let fixture = SkippedNameFixture::new(make_entry, true);
        fs::remove_file(fixture.dest.join("gone")).expect("remove extraneous file");
        fixture
            .run(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .delete_during()
                    .max_deletions(Some(0)),
            )
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
        fixture.assert_only_extraneous_deleted(kind);
    }
}

/// A dry run must announce the deletions the real run makes, and no others.
#[cfg(unix)]
#[test]
fn dry_run_reports_no_deletion_for_a_skipped_name() {
    for (kind, make_entry) in SKIPPED_ENTRIES {
        let fixture = SkippedNameFixture::new(make_entry, true);
        let report = fixture
            .run(
                LocalCopyExecution::DryRun,
                LocalCopyOptions::default().delete_during(),
            )
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
        let deleted: Vec<&Path> = report
            .records()
            .iter()
            .filter(|record| record.action() == &LocalCopyAction::EntryDeleted)
            .map(LocalCopyRecord::relative_path)
            .collect();
        assert_eq!(deleted, [Path::new("gone")], "{kind}");
    }
}

/// `--copy-links` and `--copy-unsafe-links` list the link's target. A target
/// that is itself skipped (a FIFO or a device) protects the name as well, and
/// so does a safe link that `--copy-unsafe-links` leaves a link without `-l`.
#[cfg(unix)]
#[test]
fn delete_keeps_the_name_of_a_followed_link_that_is_skipped() {
    let copy_links = LocalCopyOptions::default().copy_links(true);
    let copy_unsafe_links = LocalCopyOptions::default().copy_unsafe_links(true);
    let to_fifo: MakeEntry = |path| {
        let fifo = path.with_file_name("../fifo");
        mkfifo_for_tests(&fifo, 0o600).expect("mkfifo");
        std::os::unix::fs::symlink("../fifo", path).expect("create symlink");
    };
    let to_device: MakeEntry = |path| {
        std::os::unix::fs::symlink("/dev/null", path).expect("create symlink");
    };
    let to_safe_file: MakeEntry = |path| {
        std::os::unix::fs::symlink("n", path).expect("create symlink");
    };
    let cells: [(&str, MakeEntry, &LocalCopyOptions); 5] = [
        ("copy-links to a fifo", to_fifo, &copy_links),
        ("copy-links to a device", to_device, &copy_links),
        ("copy-unsafe-links to a fifo", to_fifo, &copy_unsafe_links),
        (
            "copy-unsafe-links to a device",
            to_device,
            &copy_unsafe_links,
        ),
        (
            "copy-unsafe-links with a safe link",
            to_safe_file,
            &copy_unsafe_links,
        ),
    ];
    for (label, make_entry, options) in cells {
        let fixture = SkippedNameFixture::new(make_entry, true);
        fixture
            .run(LocalCopyExecution::Apply, options.clone().delete_during())
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        fixture.assert_only_extraneous_deleted(label);
    }
}

/// The other side of the rule: an entry upstream does not list protects
/// nothing. make_file() returns NULL for a link whose target is missing when
/// it has to be followed (flist.c:1674-1701), so with `--ignore-errors` the
/// sweep removes the destination's entry of that name.
#[cfg(unix)]
#[test]
fn delete_removes_the_name_of_an_unlisted_broken_link() {
    let fixture = SkippedNameFixture::new(
        |path| std::os::unix::fs::symlink("../nowhere", path).expect("create symlink"),
        true,
    );
    // The result is not checked: upstream exits 23 for the broken link, and a
    // local copy does not report it yet (#9392).
    let _ = fixture.run(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .copy_unsafe_links(true)
            .ignore_errors(true)
            .delete_during(),
    );
    assert!(!fixture.dest.join("b").exists());
}

/// A `--fake-super` placeholder is listed as the special file its `%stat`
/// records (xattrs.c:1372 x_lstat()), so without `--specials` it is skipped and
/// its name protects the destination's entry.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn delete_keeps_the_name_of_a_skipped_fake_super_placeholder() {
    let fixture = SkippedNameFixture::new(
        |path| {
            fs::write(path, b"").expect("write placeholder");
            let stat = ::metadata::FakeSuperStat {
                mode: 0o010_600,
                uid: 0,
                gid: 0,
                rdev: None,
            };
            ::metadata::store_fake_super(path, &stat).expect("record fifo mode");
        },
        true,
    );
    fixture
        .run(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().fake_super(true).delete_during(),
        )
        .expect("copy succeeds");
    fixture.assert_only_extraneous_deleted("fake-super placeholder");
}
