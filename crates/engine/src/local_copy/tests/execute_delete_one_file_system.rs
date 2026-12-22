/// `-x --delete` on a local copy: which destination directories the delete pass
/// may list, and what it leaves alone inside them.
///
/// upstream: generator.c:351-361 `delete_in_dir()`. Sweeping a directory
/// upstream skips destroys files on a filesystem the user mounted there, so
/// every cell states its survivors as well as its victims.
#[cfg(unix)]
mod delete_one_file_system {
    use super::*;

    const ROOT: u64 = 1;
    const MOUNT: u64 = 2;
    const OTHER: u64 = 3;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Timing {
        Before,
        During,
        Delay,
        After,
    }

    const TIMINGS: [Timing; 4] = [
        Timing::Before,
        Timing::During,
        Timing::Delay,
        Timing::After,
    ];

    fn options(timing: Timing) -> LocalCopyOptions {
        let options = LocalCopyOptions::default().one_file_system(true);
        match timing {
            Timing::Before => options.delete_before(true),
            Timing::During => options.delete_during(),
            Timing::Delay => options.delete_delay(true),
            Timing::After => options.delete_after(true),
        }
    }

    struct Fixture {
        temp: tempfile::TempDir,
        mounts: Vec<(PathBuf, u64)>,
    }

    impl Fixture {
        /// `source` and `dest` name the files of the two trees; `mounts` puts
        /// destination directories on another device.
        fn new(source: &[&str], dest: &[&str], mounts: &[(&str, u64)]) -> Self {
            let temp = tempdir().expect("tempdir");
            for (tree, files) in [("s", source), ("d", dest)] {
                fs::create_dir_all(temp.path().join(tree)).expect("tree root");
                for file in files {
                    let path = temp.path().join(tree).join(file);
                    fs::create_dir_all(path.parent().expect("parent")).expect("parents");
                    fs::write(&path, tree).expect("file");
                }
            }
            let mounts = mounts
                .iter()
                .map(|(name, device)| (temp.path().join("d").join(name), *device))
                .collect();
            Self { temp, mounts }
        }

        fn run(
            &self,
            operands: &[&str],
            mode: LocalCopyExecution,
            options: LocalCopyOptions,
        ) -> LocalCopySummary {
            let source = self.temp.path().join("s");
            let mut args: Vec<OsString> = operands
                .iter()
                .map(|operand| {
                    // The dot marks where a --relative name starts.
                    let mut arg = source.clone().into_os_string();
                    arg.push("/./");
                    arg.push(operand);
                    arg
                })
                .collect();
            args.push(self.temp.path().join("d").into_os_string());
            let plan = LocalCopyPlan::from_operands(&args).expect("plan");
            let mounts = self.mounts.clone();
            with_device_id_override(
                move |path, _| {
                    path.ancestors()
                        .find_map(|dir| mounts.iter().find(|(mount, _)| mount == dir))
                        .map_or(Some(ROOT), |(_, device)| Some(*device))
                },
                || plan.execute_with_options(mode, options),
            )
            .expect("copy succeeds")
        }

        #[track_caller]
        fn check(&self, survivors: &[&str], victims: &[&str], cell: impl std::fmt::Debug) {
            let exists = |name: &str| self.temp.path().join("d").join(name).exists();
            for survivor in survivors {
                assert!(exists(survivor), "{survivor} must survive: {cell:?}");
            }
            for victim in victims {
                assert!(!exists(victim), "{victim} must go: {cell:?}");
            }
        }
    }

    /// The reported data loss: `top` is a mount, `top/sub` is mounted from the
    /// root's filesystem again. Only `top`'s own filesystem is open.
    #[test]
    fn a_mounted_operand_is_swept_and_the_root_filesystem_below_it_is_not() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["top/f", "top/sub/keep"],
                &["top/stale", "top/sub/extra", "top/gone/f", "top/pin/f"],
                &[("top", MOUNT), ("top/sub", ROOT), ("top/pin", ROOT)],
            );
            fixture.run(&["top"], LocalCopyExecution::Apply, options(timing));
            fixture.check(
                &["top/sub/extra", "top/pin/f"],
                &["top/stale", "top/gone"],
                timing,
            );
        }
    }

    /// Without `-x` the devices play no part.
    #[test]
    fn without_one_file_system_every_directory_is_swept() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["top/f", "top/sub/keep"],
                &["top/stale", "top/sub/extra"],
                &[("top", MOUNT), ("top/sub", ROOT)],
            );
            fixture.run(
                &["top"],
                LocalCopyExecution::Apply,
                options(timing).one_file_system(false),
            );
            fixture.check(&[], &["top/stale", "top/sub/extra"], timing);
        }
    }

    /// `a` opens MOUNT for `b/sub`, which sorts after it; `b` opens nothing for
    /// `a/sub`. The operands are given in reverse, so command-line order would
    /// swap the two results.
    #[test]
    fn an_operand_opens_its_filesystem_only_to_later_directories() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["a/f", "a/sub/keep", "b/f", "b/sub/keep"],
                &["a/sub/extra", "b/stale", "b/sub/extra"],
                &[("a", MOUNT), ("a/sub", OTHER), ("b", OTHER), ("b/sub", MOUNT)],
            );
            fixture.run(&["b", "a"], LocalCopyExecution::Apply, options(timing));
            fixture.check(&["a/sub/extra"], &["b/stale", "b/sub/extra"], timing);
        }
    }

    /// `a.b/` sorts before `a/`, so the filesystem of `a.b` is open when
    /// `a/sub` is reached. Path-component order has it the other way round.
    #[test]
    fn the_order_is_that_of_the_file_list() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["a/f", "a/sub/keep", "a.b/f"],
                &["a/sub/extra", "a.b/stale"],
                &[("a.b", MOUNT), ("a/sub", MOUNT)],
            );
            fixture.run(&["a", "a.b"], LocalCopyExecution::Apply, options(timing));
            fixture.check(&[], &["a/sub/extra", "a.b/stale"], timing);
        }
    }

    /// A copied root opens the root's filesystem and no other.
    #[test]
    fn copied_contents_open_the_root_filesystem_only() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["f", "d/keep", "m/keep"],
                &["stale", "d/stale", "m/extra"],
                &[("m", MOUNT)],
            );
            fixture.run(&[""], LocalCopyExecution::Apply, options(timing));
            fixture.check(&["m/extra"], &["stale", "d/stale"], timing);
        }
    }

    /// The parents `--relative` implies are listed without contents: `a` opens
    /// nothing, so `c/d` stays closed.
    #[test]
    fn an_implied_parent_opens_no_filesystem() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["a/b/f", "c/d/f"],
                &["a/b/stale", "c/stale", "c/d/extra"],
                &[("a", OTHER), ("a/b", MOUNT), ("c/d", OTHER)],
            );
            fixture.run(
                &["a/b/", "c/"],
                LocalCopyExecution::Apply,
                options(timing).relative_paths(true),
            );
            fixture.check(&["c/d/extra"], &["a/b/stale", "c/stale"], timing);
        }
    }

    /// `--delete-delay` replays its victims after the walk, against the device
    /// of the last directory listed: `a/gone/sub` then looks like a mount
    /// point. The other timings judge it from `a`.
    ///
    /// upstream: generator.c:300 `do_delayed_deletions()` with
    /// flist.c:1719.
    #[test]
    fn a_delayed_replay_measures_against_the_last_directory() {
        for max_delete in [None, Some(100)] {
            for timing in TIMINGS {
                let fixture = Fixture::new(
                    &["a/f", "b/f"],
                    &["a/gone/f", "a/gone/sub/f", "b/gone/sub/f"],
                    &[("a", MOUNT), ("b", OTHER)],
                );
                fixture.run(
                    &["a", "b"],
                    LocalCopyExecution::Apply,
                    options(timing).max_deletions(max_delete),
                );
                let cell = (timing, max_delete);
                if timing == Timing::Delay {
                    fixture.check(&["a/gone/sub/f"], &["a/gone/f", "b/gone"], cell);
                } else {
                    fixture.check(&[], &["a/gone", "b/gone"], cell);
                }
            }
        }
    }

    /// An operand directory this run creates takes the device the pass is on,
    /// so `b` does not open the root's filesystem to `c/sub`. It does once it
    /// is found on disk: in the `--delete-after` pass, or on the later visit of
    /// incremental recursion with directory times to keep.
    ///
    /// upstream: generator.c:1952-1953, :425-431 and :1856-1872.
    #[test]
    fn a_created_operand_opens_a_filesystem_only_when_visited_again() {
        for (timing, revisited, survives) in [
            (Timing::Before, false, true),
            (Timing::During, false, true),
            (Timing::Delay, false, true),
            (Timing::After, false, false),
            (Timing::During, true, false),
            (Timing::Delay, true, false),
        ] {
            let fixture = Fixture::new(
                &["a/f", "b/f", "c/f", "c/sub/keep"],
                &["a/stale", "c/stale", "c/sub/extra"],
                &[("a", MOUNT), ("c", OTHER), ("c/sub", ROOT)],
            );
            fixture.run(
                &["a", "b", "c"],
                LocalCopyExecution::Apply,
                options(timing).inc_recurse(revisited).times(revisited),
            );
            let cell = (timing, revisited);
            fixture.check(&[], &["a/stale", "c/stale"], cell);
            if survives {
                fixture.check(&["c/sub/extra"], &[], cell);
            } else {
                fixture.check(&[], &["c/sub/extra"], cell);
            }
        }
    }

    /// Operands of mixed shape are walked in command-line order. `top` comes
    /// first here but sorts after `aa`, which upstream therefore leaves alone;
    /// walking it later must not delete in it.
    #[test]
    fn operands_out_of_list_order_open_nothing_to_each_other() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["top/f", "src/aa/keep"],
                &["top/stale", "aa/extra"],
                &[("top", MOUNT), ("aa", MOUNT)],
            );
            fixture.run(
                &["top", "src/"],
                LocalCopyExecution::Apply,
                options(timing),
            );
            fixture.check(&["aa/extra"], &["top/stale"], timing);
        }
    }

    /// `top` is reached first inside `src/`, where it is closed, and then as an
    /// operand of its own, which opens it.
    #[test]
    fn a_directory_closed_inside_one_operand_opens_as_another() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["src/top/f", "top/g"],
                &["top/stale"],
                &[("top", MOUNT)],
            );
            fixture.run(
                &["src/", "top"],
                LocalCopyExecution::Apply,
                options(timing),
            );
            fixture.check(&["top/f", "top/g"], &["top/stale"], timing);
        }
    }

    /// `-n` is how a user checks a delete first, so it must name what the real
    /// run removes: the same count, with a missing operand directory skipped.
    /// `zz` sorts last, so creating it opens nothing to `top/sub`.
    #[test]
    fn a_dry_run_counts_the_same_victims() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["zz/f", "top/f", "top/sub/keep"],
                &["top/stale", "top/sub/extra"],
                &[("top", MOUNT), ("top/sub", ROOT)],
            );
            let run = |mode| fixture.run(&["zz", "top"], mode, options(timing));
            assert_eq!(run(LocalCopyExecution::DryRun).items_deleted(), 1);
            fixture.check(&["top/stale", "top/sub/extra"], &["zz"], timing);
            assert_eq!(run(LocalCopyExecution::Apply).items_deleted(), 1);
            fixture.check(&["top/sub/extra"], &["top/stale"], timing);
        }
    }
}
