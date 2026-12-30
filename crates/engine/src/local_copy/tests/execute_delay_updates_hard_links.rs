// `-H --delay-updates` on a local copy.
//
// The new data of the first name is staged until the end of the run, so a later
// name that is linked at once would share the OLD file, exit 0.
//
// upstream: hlink.c:336-358 hard_link_check() makes a later name wait for the
// one being transferred; receiver.c:746 handle_delayed_updates() renames the
// staged files, and hlink.c:510 finish_hard_link() then links the waiting names.

/// Runs an action once, at the record of one name.
struct AtRecord<F> {
    name: &'static str,
    action: Option<F>,
}

impl<F: FnOnce()> LocalCopyRecordHandler for AtRecord<F> {
    fn handle(&mut self, record: LocalCopyRecord) {
        if record.relative_path() == Path::new(self.name)
            && let Some(action) = self.action.take()
        {
            action();
        }
    }
}

/// A source with groups of linked files, and older files in the destination.
struct LinkedFixture {
    temp: tempfile::TempDir,
}

impl LinkedFixture {
    /// Each group is one source file under all its names, with the contents
    /// `new-<first name>`. Every name holds `old-<name>` in the destination.
    fn new(groups: &[&[&str]]) -> Self {
        let fixture = Self {
            temp: create_tempdir(),
        };
        fs::create_dir(fixture.src("")).expect("mkdir source");
        fs::create_dir(fixture.dst("")).expect("mkdir destination");
        for group in groups {
            let first = fixture.src(group[0]);
            fs::write(&first, format!("new-{}", group[0])).expect("write source");
            for name in *group {
                if *name != group[0] {
                    fs::hard_link(&first, fixture.src(name)).expect("link source");
                }
                let old = fixture.dst(name);
                fs::write(&old, format!("old-{name}")).expect("write old file");
                set_file_mtime(&old, FileTime::from_unix_time(1_000_000_000, 0))
                    .expect("backdate old file");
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

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dst(name)).expect("read destination")
    }

    /// The names left in the source.
    fn sources(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.src(""))
            .expect("list source")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.into_string().expect("UTF-8 name")
            })
            .collect();
        names.sort();
        names
    }

    fn assert_one_file(&self, names: &[&str]) {
        use std::os::unix::fs::MetadataExt;

        let inode = |name: &str| fs::metadata(self.dst(name)).expect("stat").ino();
        for name in names {
            assert_eq!(inode(name), inode(names[0]), "{name} must share the file");
        }
    }

    /// Copies `src/` to `dst/` and calls `action` at the record of `name`.
    fn copy(
        &self,
        options: LocalCopyOptions,
        name: &'static str,
        action: impl FnOnce(),
    ) -> Result<(), LocalCopyError> {
        // `join("")` leaves the trailing slash that copies the contents.
        let operands = ["src", "dst"].map(|dir| self.temp.path().join(dir).join("").into());
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
        let mut handler = AtRecord {
            name,
            action: Some(action),
        };
        let result = plan.execute_with_options_and_handler(
            LocalCopyExecution::Apply,
            options,
            Some(&mut handler),
        );
        assert!(handler.action.is_none(), "the run must reach {name}");
        result.map(|_summary| ())
    }
}

fn delayed_links() -> LocalCopyOptions {
    LocalCopyOptions::default()
        .recursive(true)
        .times(true)
        .hard_links(true)
        .delay_updates(true)
}

/// Every later name gets the new data, in each group, also with a
/// `--partial-dir` of the user, and the sources go only because it did.
#[test]
fn delayed_later_names_get_the_new_data() {
    for options in [
        delayed_links(),
        delayed_links().with_partial_directory(Some(".pd")),
        delayed_links().remove_source_files(true),
    ] {
        let removes = options.remove_source_files_enabled();
        let fixture = LinkedFixture::new(&[&["a", "b", "c"], &["m", "n"], &["z"]]);

        fixture.copy(options, "z", || {}).expect("copy");

        for (name, contents) in [
            ("a", "new-a"),
            ("b", "new-a"),
            ("c", "new-a"),
            ("m", "new-m"),
            ("n", "new-m"),
            ("z", "new-z"),
        ] {
            assert_eq!(fixture.read(name), contents, "{name}");
        }
        fixture.assert_one_file(&["a", "b", "c"]);
        fixture.assert_one_file(&["m", "n"]);
        assert_eq!(fixture.sources().is_empty(), removes);
        assert!(!fixture.dst(".pd").exists());
        assert!(!fixture.dst(".~tmp~").exists());
    }
}

/// Until the renames at the end no name changes, so a reader of the
/// destination never sees one group half new. The first name is not renamed
/// early for the sake of the second.
#[test]
fn delayed_later_names_wait_for_the_end_of_the_run() {
    let fixture = LinkedFixture::new(&[&["a", "b"], &["z"]]);
    fs::remove_file(fixture.dst("b")).expect("remove old file");
    fs::create_dir(fixture.dst("b")).expect("mkdir in the way");
    fs::write(fixture.dst("b/kept"), b"old").expect("write");

    fixture
        .copy(delayed_links().force_replacements(true), "z", || {
            assert_eq!(fixture.read("a"), "old-a");
            assert_eq!(fixture.read("b/kept"), "old");
        })
        .expect("copy");

    assert_eq!(fixture.read("b"), "new-a");
    fixture.assert_one_file(&["a", "b"]);
}

/// A first name that is not renamed leaves its group alone: linking it would
/// spread the old data, and removing the sources would lose the new. The other
/// files are still finished.
///
/// upstream: receiver.c:770-778 - only a renamed file is reported with
/// send_msg_success().
#[test]
fn delayed_group_stays_when_its_first_name_is_not_renamed() {
    let fixture = LinkedFixture::new(&[&["a", "b", "c"], &["m", "n"], &["z"]]);

    let error = fixture
        .copy(delayed_links().remove_source_files(true), "z", || {
            fs::remove_file(fixture.dst("a")).expect("remove");
            fs::create_dir(fixture.dst("a")).expect("mkdir");
            fs::write(fixture.dst("a/x"), b"x").expect("write");
        })
        .expect_err("a file was not updated");

    assert_eq!(error.exit_code(), 23);
    assert_eq!(fixture.read("b"), "old-b");
    assert_eq!(fixture.read("c"), "old-c");
    assert_eq!(fixture.sources(), ["a", "b", "c"]);
    for (name, contents) in [("m", "new-m"), ("n", "new-m"), ("z", "new-z")] {
        assert_eq!(fixture.read(name), contents, "{name}");
    }
}

/// A name that cannot be linked (`EMLINK`) is copied, and the names after it are
/// linked to that copy once it is renamed.
///
/// upstream: hlink.c:581-595 finish_hard_link() makes it the group's file.
#[test]
fn delayed_name_that_cannot_be_linked_is_copied() {
    let fixture = LinkedFixture::new(&[&["a", "b", "c"], &["z"]]);
    let first = fixture.dst("a");

    with_hard_link_override(
        move |source, destination| {
            if source == first {
                return Err(io::Error::from_raw_os_error(fast_io::errno::EMLINK));
            }
            fs::hard_link(source, destination)
        },
        || fixture.copy(delayed_links(), "z", || {}),
    )
    .expect_err("the refused link is reported");

    for name in ["a", "b", "c"] {
        assert_eq!(fixture.read(name), "new-a", "{name}");
    }
    fixture.assert_one_file(&["b", "c"]);
}

/// A waiting name belongs to its own operand. With `--relative` its source is
/// removed from the directory where that operand starts, not the last one's.
#[test]
fn delayed_later_name_is_finished_for_its_own_operand() {
    let fixture = LinkedFixture::new(&[]);
    for operand in ["one", "two", "three"] {
        fs::create_dir(fixture.src(operand)).expect("mkdir");
    }
    fs::write(fixture.src("one/a"), b"new").expect("write");
    fs::hard_link(fixture.src("one/a"), fixture.src("two/b")).expect("link");
    fs::write(fixture.src("three/z"), b"z").expect("write");
    fs::write(fixture.dst("b"), b"older").expect("write");

    let operands = [
        fixture.src("one/./a").into_os_string(),
        fixture.src("two/./b").into_os_string(),
        fixture.src("three/./z").into_os_string(),
        fixture.dst("").into_os_string(),
    ];
    LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            delayed_links()
                .relative_paths(true)
                .remove_source_files(true),
        )
        .expect("copy");

    assert_eq!(fixture.read("b"), "new");
    fixture.assert_one_file(&["a", "b"]);
    for source in ["one/a", "two/b", "three/z"] {
        assert!(!fixture.src(source).exists(), "{source} was delivered");
    }
}
