/// `-x --delete` on a local copy: which destination directories the delete pass
/// may list, and what it leaves alone inside them.
///
/// upstream: generator.c:377-387 `delete_in_dir()`. Sweeping a directory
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

    const TIMINGS: [Timing; 4] = [Timing::Before, Timing::During, Timing::Delay, Timing::After];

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
            self.try_run(operands, mode, options)
                .expect("copy succeeds")
        }

        fn try_run(
            &self,
            operands: &[&str],
            mode: LocalCopyExecution,
            options: LocalCopyOptions,
        ) -> Result<LocalCopySummary, LocalCopyError> {
            let source = self.temp.path().join("s");
            let mut args: Vec<OsString> = operands
                .iter()
                .map(|operand| {
                    // The dot marks where a --relative name starts, unless the
                    // operand has its own.
                    let mut arg = source.clone().into_os_string();
                    arg.push(if operand.contains("/./") { "/" } else { "/./" });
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
                &[
                    ("a", MOUNT),
                    ("a/sub", OTHER),
                    ("b", OTHER),
                    ("b/sub", MOUNT),
                ],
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
    /// upstream: generator.c:317 `do_delayed_deletions()` with
    /// flist.c:1778.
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
    /// upstream: generator.c:2353-2354, :451-457 and :2253-2271.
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
            fixture.run(&["top", "src/"], LocalCopyExecution::Apply, options(timing));
            fixture.check(&["aa/extra"], &["top/stale"], timing);
        }
    }

    /// `top` is reached first inside `src/`, where it is closed, and then as an
    /// operand of its own, which opens it.
    #[test]
    fn a_directory_closed_inside_one_operand_opens_as_another() {
        for timing in TIMINGS {
            let fixture = Fixture::new(&["src/top/f", "top/g"], &["top/stale"], &[("top", MOUNT)]);
            fixture.run(&["src/", "top"], LocalCopyExecution::Apply, options(timing));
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

    /// The reported data loss. `top` is mounted and holds the directory `x`
    /// where the source has a file; `x/m` is back on the root's filesystem.
    /// Once the delete pass is in `top`, `x/m` is a mount point and keeps its
    /// files. With `--delete-after` no pass has run yet, so the root's device
    /// decides and the ordinary `x/sub` stays too.
    ///
    /// upstream: delete.c:169, :206-214 with the `filesystem_dev` of
    /// generator.c:377-387.
    #[test]
    fn a_directory_in_the_way_keeps_the_mount_inside_it() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["top/x"],
                &["top/x/stale", "top/x/m/extra", "top/x/sub/extra"],
                &[("top", MOUNT), ("top/x/m", ROOT)],
            );
            let result = fixture.try_run(&["top"], LocalCopyExecution::Apply, options(timing));
            assert!(result.is_err(), "x cannot be replaced: {timing:?}");
            fixture.check(&["top/x/m/extra"], &["top/x/stale"], timing);
            if timing == Timing::After {
                fixture.check(&["top/x/sub/extra"], &[], timing);
            } else {
                fixture.check(&[], &["top/x/sub/extra"], timing);
            }
        }
    }

    /// A second source changes neither which files of the directory in the way
    /// go nor that the run reports it.
    ///
    /// upstream: generator.c:2595-2623 has no count of the sources.
    #[test]
    fn a_directory_in_the_way_of_one_of_two_sources_keeps_the_mount_inside_it() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["other/f", "top/x"],
                &[
                    "other/f2",
                    "top/x/stale",
                    "top/x/m/extra",
                    "top/x/sub/extra",
                ],
                &[("top", MOUNT), ("top/x/m", ROOT)],
            );
            let result = fixture.try_run(
                &["other", "top"],
                LocalCopyExecution::Apply,
                options(timing),
            );
            assert!(result.is_err(), "x cannot be replaced: {timing:?}");
            fixture.check(&["other/f", "top/x/m/extra"], &["top/x/stale"], timing);
            if timing == Timing::After {
                fixture.check(&["top/x/sub/extra"], &[], timing);
            } else {
                fixture.check(&[], &["top/x/sub/extra"], timing);
            }
        }
    }

    /// Without the inner mount nothing in `x` is foreign, so the file takes its
    /// place instead of failing the run.
    #[test]
    fn an_ordinary_directory_in_the_way_on_a_mounted_operand_is_cleared() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            let fixture = Fixture::new(
                &["top/x"],
                &["top/x/stale", "top/x/sub/extra"],
                &[("top", MOUNT)],
            );
            fixture.run(&["top"], LocalCopyExecution::Apply, options(timing));
            assert!(
                fixture.temp.path().join("d/top/x").is_file(),
                "x was replaced: {timing:?}"
            );
        }
    }

    /// `--delete-before` has listed `z` by the time `top/x` is replaced, so the
    /// root's device decides there; a pass during the walk is still in `top`,
    /// also when its deletions are put off to the end.
    ///
    /// upstream: generator.c:3290-3291 against generator.c:2362-2365.
    #[test]
    fn delete_before_decides_by_the_last_operand() {
        for (timing, survives) in [
            (Timing::Before, true),
            (Timing::During, false),
            (Timing::Delay, false),
        ] {
            let fixture = Fixture::new(
                &["top/x", "z/f"],
                &["top/x/sub/extra", "z/stale"],
                &[("top", MOUNT)],
            );
            let result = fixture.try_run(
                &["top", "z"],
                LocalCopyExecution::Apply,
                options(timing).force_replacements(true),
            );
            assert_eq!(result.is_err(), survives, "{timing:?}");
            if survives {
                fixture.check(&["top/x/sub/extra"], &["z/stale"], timing);
            } else {
                fixture.check(&["top/x"], &["top/x/sub/extra", "z/stale"], timing);
            }
        }
    }

    /// With `--relative` the operands are walked as given, which must not
    /// decide what is on another filesystem: `p/q/m/x`, in the way of the file
    /// `p/q/m`, is judged where the sorted list has the delete pass by then.
    /// `--delete-before` has passed over `z`; a pass during the walk has not
    /// reached it yet, whichever operand came first. A mounted `p/q/m/x` stays
    /// in every case.
    ///
    /// upstream: generator.c:3290-3291 and :2362-2365.
    #[test]
    fn relative_operands_make_room_on_the_filesystem_of_the_sorted_pass() {
        let source = ["p/k", "p/q/m", "z/k"];
        let dest = ["p/q/m/x/v", "z/old"];
        let p_mounted: &[(&str, u64)] = &[("p", MOUNT)];
        let z_mounted: &[(&str, u64)] = &[("z", MOUNT)];
        let z_and_x_mounted: &[(&str, u64)] = &[("z", MOUNT), ("p/q/m/x", MOUNT)];
        for (mounts, operands, before, during) in [
            (p_mounted, ["z", "p/q/"], true, false),
            (p_mounted, ["z", "p"], true, false),
            (p_mounted, ["p", "z"], true, false),
            (z_mounted, ["z", "p/q/"], true, false),
            (z_mounted, ["z", "p/q/m"], true, false),
            (z_and_x_mounted, ["z", "p/q/m"], true, true),
            (z_and_x_mounted, ["z/", "p/q/m"], true, true),
        ] {
            for (timing, survives) in [
                (Timing::Before, before),
                (Timing::During, during),
                (Timing::Delay, during),
            ] {
                let fixture = Fixture::new(&source, &dest, mounts);
                let result = fixture.try_run(
                    &operands,
                    LocalCopyExecution::Apply,
                    options(timing)
                        .relative_paths(true)
                        .force_replacements(true),
                );
                let cell = (mounts, operands, timing);
                assert_eq!(result.is_err(), survives, "{cell:?}");
                if survives {
                    fixture.check(&["p/q/m/x/v"], &["z/old"], cell);
                } else {
                    fixture.check(&["p/q/m"], &["p/q/m/x", "z/old"], cell);
                }
            }
        }
    }

    /// `b/s` is on the filesystem `a` opened, so `--delete-before` goes into it
    /// and ends there, not on that of the operand `b`. A directory the filter
    /// rules leave out is not visited.
    ///
    /// upstream: generator.c:383-386.
    #[test]
    fn delete_before_ends_in_the_last_directory_it_may_enter() {
        for (excluded, survives) in [(false, false), (true, true)] {
            let fixture = Fixture::new(
                &["a/x", "b/s/f"],
                &["a/x/sub/v", "b/old", "b/s/old"],
                &[("a", MOUNT), ("b", OTHER), ("b/s", MOUNT)],
            );
            let rules = excluded.then(|| FilterRule::exclude("/b/s/"));
            let filters = FilterSet::from_rules(rules).expect("filters");
            let result = fixture.try_run(
                &["a", "b"],
                LocalCopyExecution::Apply,
                options(Timing::Before)
                    .force_replacements(true)
                    .filters(Some(filters)),
            );
            assert_eq!(result.is_err(), survives, "excluded: {excluded}");
            if survives {
                fixture.check(&["a/x/sub/v", "b/s/old"], &["b/old"], excluded);
            } else {
                fixture.check(&["a/x"], &["a/x/sub", "b/old", "b/s/old"], excluded);
            }
        }
    }

    /// Under `--copy-links` a dangling symlink is a read error of the directory
    /// that holds it, for root too.
    fn dangle(fixture: &Fixture, name: &str) {
        let link = fixture.temp.path().join("s").join(name);
        std::os::unix::fs::symlink("nowhere", link).expect("symlink");
    }

    /// `a/u` cannot be read in full. Where that is known before the first
    /// deletion, `a` is not entered: its extra file stays, and `a/m`, in the
    /// way of a file, is judged on the root's filesystem. With incremental
    /// recursion a pass during the walk is in `a` first.
    ///
    /// upstream: generator.c:365-373 against generator.c:377-387.
    #[test]
    fn a_read_error_known_first_opens_no_filesystem() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            for inc_recurse in [false, true] {
                for ignore_errors in [false, true] {
                    let fixture = Fixture::new(
                        &["a/k", "a/m", "a/u/f"],
                        &["a/m/sub/v", "a/extra"],
                        &[("a", MOUNT)],
                    );
                    dangle(&fixture, "a/u/gone");
                    let _ = fixture.try_run(
                        &["a"],
                        LocalCopyExecution::Apply,
                        options(timing)
                            .force_replacements(true)
                            .copy_links(true)
                            .inc_recurse(inc_recurse)
                            .ignore_errors(ignore_errors),
                    );
                    let cell = (timing, inc_recurse, ignore_errors);
                    let entered = ignore_errors || inc_recurse && timing != Timing::Before;
                    if entered {
                        fixture.check(&["a/m"], &["a/m/sub", "a/extra"], cell);
                    } else {
                        fixture.check(&["a/m/sub/v", "a/extra"], &[], cell);
                    }
                }
            }
        }
    }

    /// Only an operand that does not exist is a missing argument. One that
    /// cannot be reached, or whose directory does not exist, is a read error
    /// under `--delete-missing-args` too, so nothing in `c` is deleted.
    ///
    /// upstream: flist.c:3004-3015 and :3034-3048.
    #[test]
    fn an_operand_that_cannot_be_reached_is_not_a_missing_one() {
        for timing in [Timing::Before, Timing::During] {
            for (relative, operand, reached) in [
                (false, "gone", true),
                (false, "nowhere/b/", false),
                (false, "loop/b/", false),
                (true, "loop/b", false),
                (true, "c/./gone", true),
                (true, "nowhere/./b", false),
                (true, "nowhere/./b/", false),
                (true, "nowhere/./", false),
                (true, "c/nowhere/./b", false),
            ] {
                let fixture = Fixture::new(&["c/k"], &["c/extra"], &[("c", MOUNT)]);
                let link = fixture.temp.path().join("s/loop");
                std::os::unix::fs::symlink("loop", link).expect("symlink");
                let result = fixture.try_run(
                    &["c", operand],
                    LocalCopyExecution::Apply,
                    options(timing)
                        .relative_paths(relative)
                        .delete_missing_args(true),
                );
                let cell = (timing, relative, operand);
                assert_eq!(result.is_ok(), reached, "{cell:?}");
                if reached {
                    fixture.check(&["c/k"], &["c/extra"], cell);
                } else {
                    fixture.check(&["c/k", "c/extra"], &[], cell);
                }
            }
        }
    }

    /// `p/q/u` cannot be read in full and sorts ahead of `z`, which the walk
    /// reaches first. The pass ends at `p/q/u`, so nothing in `z` is deleted.
    ///
    /// upstream: generator.c:365-373; the error arrives with the contents of
    /// `p/q/u`.
    #[test]
    fn a_read_error_ends_the_pass_for_every_later_directory() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            for inc_recurse in [false, true] {
                let fixture = Fixture::new(
                    &["p/q/k", "p/q/u/f", "z/m"],
                    &["p/q/k", "z/m/sub/v", "z/extra"],
                    &[("z", MOUNT)],
                );
                dangle(&fixture, "p/q/u/gone");
                let _ = fixture.try_run(
                    &["z", "p/q"],
                    LocalCopyExecution::Apply,
                    options(timing)
                        .relative_paths(true)
                        .force_replacements(true)
                        .copy_links(true)
                        .inc_recurse(inc_recurse),
                );
                let cell = (timing, inc_recurse);
                fixture.check(&["z/m/sub/v", "z/extra"], &[], cell);
            }
        }
    }

    /// The same with the contents of `p` as an operand: the walk sweeps `z`
    /// before it meets the error in `u`, which sorts ahead of `z`.
    #[test]
    fn a_read_error_in_copied_contents_ends_the_pass_for_an_earlier_operand() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            for inc_recurse in [false, true] {
                let fixture = Fixture::new(&["p/u/f", "z/k"], &["z/extra"], &[("z", MOUNT)]);
                dangle(&fixture, "p/u/gone");
                let _ = fixture.try_run(
                    &["z", "p/"],
                    LocalCopyExecution::Apply,
                    options(timing).copy_links(true).inc_recurse(inc_recurse),
                );
                fixture.check(&["z/extra"], &[], (timing, inc_recurse));
            }
        }
    }

    /// The merge file in `z/sub` cannot be parsed. The sender exits on it while
    /// it still builds the list, so nothing is deleted on the way there.
    ///
    /// upstream: exclude.c:136.
    #[test]
    fn a_bad_merge_file_ends_the_run_before_a_filesystem_opens() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            for inc_recurse in [false, true] {
                let fixture = Fixture::new(
                    &["a/f", "z/f", "z/sub/.rules"],
                    &["a/old", "z/old"],
                    &[("z", MOUNT)],
                );
                fs::write(fixture.temp.path().join("s/z/sub/.rules"), "bogus rule\n")
                    .expect("merge file");
                let program = FilterProgram::new([FilterProgramEntry::DirMerge(
                    DirMergeRule::new(".rules", DirMergeOptions::default()),
                )])
                .expect("program compiles");
                let result = fixture.try_run(
                    &["a", "z"],
                    LocalCopyExecution::Apply,
                    options(timing)
                        .with_filter_program(Some(program))
                        .inc_recurse(inc_recurse),
                );
                let cell = (timing, inc_recurse);
                assert_eq!(result.expect_err("bad rule").exit_code(), 1, "{cell:?}");
                fixture.check(&["a/old", "z/old"], &[], cell);
            }
        }
    }

    /// A merge file that cannot be opened, here a symlink to itself, is no
    /// syntax error: everything outside its directory is still copied.
    #[test]
    fn an_unreadable_merge_file_does_not_end_the_run() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["a/f", "z/f", "z/sub/g"],
                &["a/old", "z/old"],
                &[("z", MOUNT)],
            );
            std::os::unix::fs::symlink(".rules", fixture.temp.path().join("s/z/sub/.rules"))
                .expect("symlink");
            let program = FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
                ".rules",
                DirMergeOptions::default(),
            ))])
            .expect("program compiles");
            let _ = fixture.try_run(
                &["a", "z"],
                LocalCopyExecution::Apply,
                options(timing).with_filter_program(Some(program)),
            );
            fixture.check(&["a/f", "z/f"], &[], timing);
        }
    }

    fn dir_merges(names: &[&str]) -> FilterProgram {
        FilterProgram::new(names.iter().map(|name| {
            FilterProgramEntry::DirMerge(DirMergeRule::new(*name, DirMergeOptions::default()))
        }))
        .expect("program compiles")
    }

    /// The rules of `z/b/.one` hold for `z/b` only, also when `z/b/.two` cannot
    /// be opened. They must not hide `x.o` in the directories next to it, nor
    /// in `a`, which is copied after `z` has been listed in advance.
    #[test]
    fn a_failed_merge_file_leaves_no_rules_behind() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["a/x.o", "z/a/x.o", "z/b/k", "z/c/x.o"],
                &["z/k"],
                &[("z", MOUNT)],
            );
            let dir = fixture.temp.path().join("s/z/b");
            fs::write(dir.join(".one"), "- *.o\n").expect("merge file");
            std::os::unix::fs::symlink(".two", dir.join(".two")).expect("symlink");
            let _ = fixture.try_run(
                &["a", "z"],
                LocalCopyExecution::Apply,
                options(timing).with_filter_program(Some(dir_merges(&[".one", ".two"]))),
            );
            fixture.check(&["a/x.o", "z/a/x.o", "z/c/x.o"], &[], timing);
        }
    }

    /// `z/sub/.two`, a symlink to itself, cannot be opened, so nobody knows which
    /// files its rules protect: nothing is deleted. That holds also where the
    /// other merge file there hides it, which leaves no read error behind.
    ///
    /// upstream: exclude.c `parse_filter_file()` goes on without the rules, and
    /// the hidden file does not end the delete pass there.
    #[test]
    fn a_merge_file_that_cannot_be_opened_stops_every_deletion() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            for (hidden, inc_recurse) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let old = ["a/old", "z/old", "zz/old"];
                let fixture =
                    Fixture::new(&["a/f", "z/f", "z/sub/g", "zz/f"], &old, &[("z", MOUNT)]);
                unopenable_merge_file(&fixture, "z/sub", hidden);
                let result = fixture.try_run(
                    &["a", "z", "zz"],
                    LocalCopyExecution::Apply,
                    options(timing)
                        .copy_links(true)
                        .inc_recurse(inc_recurse)
                        .with_filter_program(Some(dir_merges(&[".one", ".two"]))),
                );
                let cell = (timing, hidden, inc_recurse);
                assert_eq!(result.expect_err("partial").exit_code(), 23, "{cell:?}");
                fixture.check(&old, &[], cell);
            }
        }
    }

    /// Puts a merge file `.two` that leads to itself into the source directory
    /// `dir`. With `hidden`, the merge file `.one` there excludes it, so it is no
    /// entry that `--copy-links` cannot read.
    fn unopenable_merge_file(fixture: &Fixture, dir: &str, hidden: bool) {
        let dir = fixture.temp.path().join("s").join(dir);
        std::os::unix::fs::symlink(".two", dir.join(".two")).expect("symlink");
        if hidden {
            fs::write(dir.join(".one"), "- .two\n").expect("merge file");
        }
    }

    /// A read error ends the delete pass, so the device to make room on stays
    /// that of the last directory the pass entered: `m`, a file in the source,
    /// does not clear a directory on another filesystem. A merge file that cannot
    /// be opened is no such error. Where the other merge file hides it, the pass
    /// goes on to every operand, although it deletes nothing.
    ///
    /// upstream: generator.c `delete_in_dir()` returns on `io_error` before it
    /// moves `filesystem_dev`.
    #[test]
    fn only_a_read_error_keeps_the_filesystem_to_make_room_on() {
        for timing in [Timing::During, Timing::Delay] {
            for (unopenable, in_the_way) in [("a/w", "c/m/sub/v"), ("c/w", "e/m/sub/v")] {
                for hidden in [false, true] {
                    let fixture = Fixture::new(
                        &["a/m", "a/w/g", "c/m", "c/w/g", "e/m", "e/w/g"],
                        &["a/m/sub/v", "c/m/sub/v", "e/m/sub/v"],
                        &[("c", MOUNT)],
                    );
                    unopenable_merge_file(&fixture, unopenable, hidden);
                    let result = fixture.try_run(
                        &["a", "c", "e"],
                        LocalCopyExecution::Apply,
                        options(timing)
                            .copy_links(true)
                            .force_replacements(true)
                            .inc_recurse(true)
                            .with_filter_program(Some(dir_merges(&[".one", ".two"]))),
                    );
                    let cell = (timing, unopenable, hidden);
                    assert_eq!(result.expect_err("partial").exit_code(), 23, "{cell:?}");
                    if hidden {
                        fixture.check(&[], &["a/m/sub/v", "c/m/sub/v", "e/m/sub/v"], cell);
                    } else {
                        fixture.check(&[in_the_way], &["a/m/sub/v"], cell);
                    }
                }
            }
        }
    }

    /// `--delete-before` has been in every directory before the first file, so
    /// room is made on the filesystem of the last one, also when a merge file
    /// that cannot be opened stopped the deletions.
    ///
    /// upstream: generator.c `do_delete_pass()` runs over the whole list first.
    #[test]
    fn a_pass_before_the_transfer_makes_room_on_the_last_filesystem_without_deleting() {
        let fixture = Fixture::new(
            &["a/m", "c/m", "c/w/g"],
            &["a/m/sub/v", "c/m/sub/v", "c/old"],
            &[("c", MOUNT)],
        );
        unopenable_merge_file(&fixture, "c/w", true);
        let result = fixture.try_run(
            &["a", "c"],
            LocalCopyExecution::Apply,
            options(Timing::Before)
                .copy_links(true)
                .force_replacements(true)
                .with_filter_program(Some(dir_merges(&[".one", ".two"]))),
        );
        assert_eq!(result.expect_err("partial").exit_code(), 23);
        fixture.check(&["a/m/sub/v", "c/old"], &["c/m/sub/v"], "before");
    }

    /// `z/sub/.rules` names a merge file that is not there. Upstream's sender
    /// exits on that while it builds the list, so nothing is deleted.
    ///
    /// upstream: exclude.c:1587 and :1721-1737.
    #[test]
    fn a_missing_nested_merge_file_ends_the_run_before_a_filesystem_opens() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            let fixture = Fixture::new(
                &["a/f", "z/f", "z/sub/.rules"],
                &["a/old", "z/old"],
                &[("z", MOUNT)],
            );
            fs::write(fixture.temp.path().join("s/z/sub/.rules"), ". missing\n")
                .expect("merge file");
            let result = fixture.try_run(
                &["a", "z"],
                LocalCopyExecution::Apply,
                options(timing).with_filter_program(Some(dir_merges(&[".rules"]))),
            );
            assert!(result.is_err(), "{timing:?}");
            fixture.check(&["a/old", "z/old"], &[], timing);
        }
    }

    /// A signal that arrives during the advance listing ends the run there. The
    /// listing can be long: a tree with links to its own parents has a new path
    /// for every way through them.
    #[test]
    fn a_signal_during_the_advance_listing_ends_the_run_before_a_deletion() {
        for timing in [Timing::Before, Timing::During, Timing::Delay] {
            let fixture = Fixture::new(
                &["a/f", "z/f"],
                &["a/f", "a/old", "z/f", "z/old"],
                &[("z", MOUNT)],
            );
            fast_io::signal::mark_shutdown();
            let result = fixture.try_run(
                &["a", "z"],
                LocalCopyExecution::Apply,
                options(timing).inc_recurse(false),
            );
            fast_io::signal::reset_shutdown_for_testing();
            assert_eq!(
                result.expect_err("interrupted").exit_code(),
                20,
                "{timing:?}"
            );
            fixture.check(&["a/old", "z/old"], &[], timing);
        }
    }

    /// A dry run makes no directory, so it never visits `a/q`, whose parent is
    /// mounted, and `z/k` is judged on the root's filesystem.
    ///
    /// upstream: generator.c:2285-2289 and :3328-3330.
    #[test]
    fn a_dry_run_opens_no_filesystem_for_a_missing_directory() {
        for dry_run in [false, true] {
            let fixture = Fixture::new(&["a/q/k", "z/k"], &["a/old", "z/k/sub/v"], &[("a", MOUNT)]);
            let mode = if dry_run {
                LocalCopyExecution::DryRun
            } else {
                LocalCopyExecution::Apply
            };
            let result = fixture.try_run(
                &["a/q", "z/k"],
                mode,
                options(Timing::During)
                    .relative_paths(true)
                    .force_replacements(true)
                    .times(true)
                    .inc_recurse(true),
            );
            fixture.check(&["z/k/sub/v"], &[], dry_run);
            assert_eq!(result.is_ok(), dry_run, "{dry_run}");
        }
    }

    /// `zz` is gone from the source and sorts ahead of the directory `top`.
    /// Only `--delete-before` has been in `top` by then, which makes `zz/sub`,
    /// on the root's filesystem, a mount point.
    ///
    /// upstream: generator.c:2157-2163.
    #[test]
    fn a_missing_operand_is_deleted_on_the_filesystem_of_the_pass() {
        for timing in TIMINGS {
            let fixture = Fixture::new(
                &["top/f"],
                &["top/stale", "zz/stale", "zz/sub/extra"],
                &[("top", MOUNT)],
            );
            fixture.run(
                &["top", "zz"],
                LocalCopyExecution::Apply,
                options(timing).delete_missing_args(true),
            );
            if timing == Timing::Before {
                fixture.check(&["zz/sub/extra"], &["zz/stale"], timing);
            } else {
                fixture.check(&[], &["zz", "top/stale"], timing);
            }
        }
    }

    /// `src/` fills the root, so the root's device decides for `x`. That the
    /// destination also has a mounted directory called `src` is a coincidence.
    #[test]
    fn a_destination_directory_named_like_the_operand_decides_nothing() {
        for timing in TIMINGS {
            let fixture =
                Fixture::new(&["src/x"], &["x/sub/extra", "src/extra"], &[("src", MOUNT)]);
            fixture.run(&["src/"], LocalCopyExecution::Apply, options(timing));
            assert!(
                fixture.temp.path().join("d/x").is_file(),
                "x was replaced: {timing:?}"
            );
            fixture.check(&["src/extra"], &[], timing);
        }
    }

    /// Every directory the run creates takes the device the pass is on, not
    /// only an operand. Here `b/n` leaves the pass on the device of `b/m`, so
    /// the delayed replay finds `b/gone/sub` on another one and keeps it.
    ///
    /// upstream: generator.c:2353-2354.
    #[test]
    fn a_created_directory_below_an_operand_moves_no_boundary() {
        let fixture = Fixture::new(
            &["a/f", "b/m/k", "b/n/k"],
            &["a/stale", "b/m/stale", "b/gone/sub/f"],
            &[("a", MOUNT), ("b/m", MOUNT)],
        );
        fixture.run(
            &["a", "b"],
            LocalCopyExecution::Apply,
            options(Timing::Delay),
        );
        fixture.check(
            &["b/gone/sub/f", "b/n/k"],
            &["a/stale", "b/m/stale"],
            Timing::Delay,
        );
    }

    /// A missing operand may itself be a mount point: it is entered. A mount
    /// inside it is not, also when it is on the filesystem of the pass.
    ///
    /// upstream: generator.c:2157-2161 calls delete_item() without a look at
    /// the mount flag; delete.c:206-214 applies to its contents only.
    #[test]
    fn a_missing_operand_on_a_mount_point_is_entered() {
        let fixture = Fixture::new(
            &["top/f"],
            &["gone/old", "gone/in/f", "gone/r/f"],
            &[("gone", MOUNT), ("gone/r", ROOT)],
        );
        fixture.run(
            &["top", "gone"],
            LocalCopyExecution::Apply,
            options(Timing::During).delete_missing_args(true),
        );
        fixture.check(&["gone/in/f", "gone/r/f"], &["gone/old"], Timing::During);
    }

    /// The same under `-xx`. `gone/in` is on another filesystem than the pass
    /// and is not listed. `gone/r` is on that of the pass: it is not entered,
    /// but it is listed, so `gone` is not empty and no rmdir is tried on the
    /// busy mount point. The dry run shows it, because it counts what it would
    /// remove.
    ///
    /// upstream: flist.c:1778-1786 and delete.c:206-214.
    #[test]
    fn a_doubled_x_lists_a_mount_of_the_filesystem_of_the_pass() {
        for timing in TIMINGS {
            for (inside, deleted) in [(&["gone/in/f", "gone/r/f"][..], 0), (&["gone/in/f"][..], 1)]
            {
                let fixture =
                    Fixture::new(&["top/f"], inside, &[("gone", MOUNT), ("gone/r", ROOT)]);
                let summary = fixture.run(
                    &["top", "gone"],
                    LocalCopyExecution::DryRun,
                    options(timing)
                        .with_one_file_system_level(2)
                        .delete_missing_args(true),
                );
                assert_eq!(summary.items_deleted(), deleted, "{timing:?} {inside:?}");
            }
        }
    }

    /// `b/x` is gone from the source and lies below the operand `b`. It is
    /// still a missing argument: the pass over `b` leaves its name alone, and
    /// its own visit measures it against the device the pass is on. With
    /// `--delete-after` that is the root's, so `b/x/y` looks like a mount point.
    ///
    /// upstream: generator.c:407, generator.c:2157-2164 and main.c:832.
    #[test]
    fn a_missing_operand_below_another_is_left_to_its_own_visit() {
        for operands in [["b", "b/x"], ["b/x", "b"]] {
            for timing in TIMINGS {
                for level in [1, 2] {
                    let fixture = Fixture::new(
                        &["b/f"],
                        &["b/old", "b/x/old", "b/x/y/old"],
                        &[("b", MOUNT)],
                    );
                    fixture.run(
                        &operands,
                        LocalCopyExecution::Apply,
                        options(timing)
                            .with_one_file_system_level(level)
                            .relative_paths(true)
                            .delete_missing_args(true),
                    );
                    let cell = (operands, timing, level);
                    if timing == Timing::After {
                        fixture.check(&["b/f", "b/x/y/old"], &["b/old", "b/x/old"], cell);
                    } else {
                        fixture.check(&["b/f"], &["b/old", "b/x"], cell);
                    }
                }
            }
        }
    }

    /// `a/c` lies below the operand `a` and is an operand too, so it opens its
    /// filesystem and is swept. The delayed replay then measures `a/y` against
    /// it and keeps `a/y/sub`. The mount `a/y/mnt` is on that very filesystem and
    /// is not entered either: `-x` asks to stay on one filesystem.
    ///
    /// upstream: flist.c:3723, generator.c:317-339 and :377-387.
    #[test]
    fn a_delayed_replay_enters_no_mount_of_the_last_filesystem() {
        for (operands, last) in [(["a", "a/c"], "a/c"), (["a", "c"], "c")] {
            for mounted in [false, true] {
                let stale = format!("{last}/z/old");
                let mut dest = vec!["a/old", "a/y/old", "a/y/sub/old", stale.as_str()];
                let mut mounts = vec![("a", MOUNT), (last, OTHER)];
                if mounted {
                    dest.push("a/y/mnt/old");
                    mounts.push(("a/y/mnt", OTHER));
                }
                let copied = format!("{last}/g");
                let fixture = Fixture::new(&["a/f", &copied], &dest, &mounts);
                fixture.run(
                    &operands,
                    LocalCopyExecution::Apply,
                    options(Timing::Delay).relative_paths(true),
                );
                let cell = (operands, mounted);
                fixture.check(&["a/y/sub/old"], &["a/old", "a/y/old", &stale], cell);
                if mounted {
                    fixture.check(&["a/y/mnt/old"], &[], cell);
                }
            }
        }
    }

    /// A nested directory that cannot be listed still gets its rmdir, as a busy
    /// mount point does, so an unreadable empty one goes with its parent.
    ///
    /// upstream: delete.c:169-173 and :232-244.
    #[test]
    fn a_nested_directory_that_cannot_be_listed_still_gets_its_rmdir() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new(&["top/f"], &["top/gone/f"], &[]);
        let locked = fixture.temp.path().join("d/top/gone/locked");
        fs::create_dir(&locked).expect("mkdir");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        // The failed listing is an I/O error, except for root, who can list it.
        let _ = fixture.try_run(&["top"], LocalCopyExecution::Apply, options(Timing::During));
        fixture.check(&["top/f"], &["top/gone"], Timing::During);
    }

    /// A dry run's rmdir reports success, so a doomed directory's subdirectory
    /// is counted although a mount point inside pins it; the top one is not.
    ///
    /// upstream: delete.c:232-244, syscall.c:1951-1953.
    #[test]
    fn a_dry_run_counts_a_nested_directory_that_a_mount_point_pins() {
        let fixture = Fixture::new(
            &["top/f"],
            &["top/gone/sub/m/f"],
            &[("top/gone/sub/m", OTHER)],
        );
        let summary = fixture.run(
            &["top"],
            LocalCopyExecution::DryRun,
            options(Timing::During),
        );
        assert_eq!(summary.items_deleted(), 1);
    }
    /// Runs `action` with the MOUNT notices on and returns the mount-point and
    /// non-empty-directory lines it printed.
    fn notices(action: impl FnOnce()) -> Vec<String> {
        let mut verbosity = logging::VerbosityConfig::default();
        verbosity.apply_info_flag("mount1").expect("info flag");
        verbosity.apply_info_flag("nonreg1").expect("info flag");
        logging::init(verbosity);
        logging::drain_events();
        action();
        logging::drain_events()
            .into_iter()
            .filter_map(|event| match event {
                logging::DiagnosticEvent::Info { message, .. } => Some(message),
                _ => None,
            })
            .filter(|line| line.contains("mount") || line.contains("non-empty"))
            .collect()
    }

    /// Under `-xx` a mount point is not in the listing, so it does not pin its
    /// parent: the real rmdir meets it. The parent is named once, not twice as
    /// under a single `-x`, and the mount is never entered or removed.
    ///
    /// upstream: flist.c:1778-1786, delete.c:173-175 and :368-372.
    #[test]
    fn a_doubled_x_leaves_the_parent_of_a_mount_point_to_its_rmdir() {
        for (level, expected) in [
            (
                1,
                vec![
                    "cannot delete non-empty directory: top/gone/sub",
                    "cannot delete non-empty directory: top/gone/sub",
                    "cannot delete non-empty directory: top/gone",
                ],
            ),
            (
                2,
                vec![
                    "[generator] skipping mount-point dir top/gone/sub/m",
                    "cannot delete non-empty directory: top/gone/sub",
                    "cannot delete non-empty directory: top/gone",
                ],
            ),
        ] {
            for timing in TIMINGS {
                let fixture = Fixture::new(
                    &["top/f"],
                    &["top/gone/sub/m/in/f", "top/gone/sub/old"],
                    &[("top/gone/sub/m", OTHER)],
                );
                let lines = notices(|| {
                    let options = options(timing).with_one_file_system_level(level);
                    let summary = fixture.run(&["top"], LocalCopyExecution::Apply, options);
                    assert_eq!(summary.items_deleted(), 1, "-x level {level}, {timing:?}");
                });
                assert_eq!(lines, expected, "{timing:?}");
                fixture.check(&["top/gone/sub/m/in/f"], &["top/gone/sub/old"], timing);
            }
        }
    }

    /// A dry run's rmdir reports success, so under `-xx` every directory above
    /// the mount point counts as deleted, and nothing is touched.
    ///
    /// upstream: syscall.c:1951-1953.
    #[test]
    fn a_doubled_x_dry_run_counts_the_directories_above_a_mount_point() {
        let fixture = Fixture::new(
            &["top/f"],
            &["top/gone/sub/m/f"],
            &[("top/gone/sub/m", OTHER)],
        );
        let options = options(Timing::During).with_one_file_system_level(2);
        let summary = fixture.run(&["top"], LocalCopyExecution::DryRun, options);
        assert_eq!(summary.items_deleted(), 2);
        fixture.check(&["top/gone/sub/m/f"], &[], Timing::During);
    }

    /// A mount point at the top of a swept directory is passed over with the
    /// listing's own line, whether or not the source has the name.
    ///
    /// upstream: flist.c:1781-1784 against generator.c:398-403.
    #[test]
    fn a_doubled_x_names_a_mount_point_as_skipped_from_the_listing() {
        for (level, expected) in [
            (1, vec!["cannot delete mount point: top/m"]),
            (
                2,
                vec![
                    "[generator] skipping mount-point dir top/kept",
                    "[generator] skipping mount-point dir top/m",
                ],
            ),
        ] {
            let fixture = Fixture::new(
                &["top/kept/f"],
                &["top/kept/extra", "top/m/f", "top/stale"],
                &[("top/kept", OTHER), ("top/m", OTHER)],
            );
            let mut lines = notices(|| {
                let options = options(Timing::During).with_one_file_system_level(level);
                fixture.run(&["top"], LocalCopyExecution::Apply, options);
            });
            lines.sort();
            assert_eq!(lines, expected);
            fixture.check(&["top/kept/extra", "top/m/f"], &["top/stale"], level);
        }
    }

    /// A directory in the way that holds only a mount point has an empty
    /// listing under `-xx`, with or without leave to empty it: the dry run
    /// succeeds and the real rmdir refuses. A single `-x` lists the mount point
    /// and refuses both.
    ///
    /// upstream: delete.c:169-178 with flist.c:1778-1786.
    #[test]
    fn a_doubled_x_dry_run_replaces_a_directory_that_holds_only_a_mount_point() {
        for recurse in [false, true] {
            for level in [1, 2] {
                let options = || {
                    LocalCopyOptions::default()
                        .force_replacements(recurse)
                        .with_one_file_system_level(level)
                };
                let cell = (recurse, level);
                let fixture = Fixture::new(&["top/x"], &["top/x/m/in/f"], &[("top/x/m", OTHER)]);
                let dry = fixture.try_run(&["top"], LocalCopyExecution::DryRun, options());
                assert_eq!(dry.is_ok(), level == 2, "{cell:?}");
                let real = fixture.try_run(&["top"], LocalCopyExecution::Apply, options());
                assert!(real.is_err(), "x cannot be replaced: {cell:?}");
                fixture.check(&["top/x/m/in/f"], &[], cell);
            }
        }
    }

    /// A listed entry beside the mount point still refuses the directory when
    /// nothing allows emptying it.
    #[test]
    fn a_doubled_x_still_refuses_a_directory_that_lists_something() {
        let fixture = Fixture::new(
            &["top/x"],
            &["top/x/m/f", "top/x/file"],
            &[("top/x/m", OTHER)],
        );
        let options = LocalCopyOptions::default().with_one_file_system_level(2);
        let dry = fixture.try_run(&["top"], LocalCopyExecution::DryRun, options);
        assert!(dry.is_err());
    }

    /// The mount point is dropped before any filter sees it, so a rule that
    /// protects its name does not keep the directory either.
    ///
    /// upstream: flist.c:1778-1786 returns ahead of is_excluded() at :1793.
    #[test]
    fn a_doubled_x_drops_a_mount_point_before_the_filters() {
        let fixture = Fixture::new(&["top/f"], &["top/gone/m/f"], &[("top/gone/m", OTHER)]);
        let filters = FilterSet::from_rules([filters::FilterRule::exclude("m")]).expect("filters");
        let options = options(Timing::During)
            .filters(Some(filters))
            .with_one_file_system_level(2);
        let summary = fixture.run(&["top"], LocalCopyExecution::DryRun, options);
        assert_eq!(summary.items_deleted(), 1);
    }

    /// A missing operand that holds only a mount point: the dry run deletes it,
    /// the real run keeps it and still succeeds.
    ///
    /// upstream: generator.c:2157-2163.
    #[test]
    fn a_doubled_x_missing_operand_is_left_to_its_rmdir() {
        for (level, deleted) in [(1, 0), (2, 1)] {
            let fixture = Fixture::new(&["top/f"], &["gone/m/f"], &[("gone/m", OTHER)]);
            let options = || {
                LocalCopyOptions::default()
                    .delete_missing_args(true)
                    .with_one_file_system_level(level)
            };
            let dry = fixture.run(&["top", "gone"], LocalCopyExecution::DryRun, options());
            assert_eq!(dry.items_deleted(), deleted, "level {level}");
            let real = fixture.run(&["top", "gone"], LocalCopyExecution::Apply, options());
            assert_eq!(real.items_deleted(), 0, "level {level}");
            fixture.check(&["gone/m/f"], &[], level);
        }
    }

    /// `-x` on one half only, as `-M-x` and `-x -M--no-x` give it: the sender's
    /// option decides whether the source directory `c/mnt`, a mount point with
    /// a dangling link in it, is read. An error the sender meets must stop the
    /// deletions, and one it never meets must not.
    ///
    /// upstream: pipe.c:146-153 `local_child()` applies `-M` to the receiver
    /// only; flist.c:1778 tests the sender's `one_file_system`.
    #[test]
    fn the_senders_option_decides_which_source_errors_count() {
        const EXTRA: [&str; 4] = ["a/old", "c/mnt/old", "c/old", "z/old"];
        for (sender, timings) in [(false, &TIMINGS[..1]), (true, &TIMINGS[..])] {
            for &timing in timings {
                let mut fixture = Fixture::new(&["a/k", "c/k", "c/mnt/k", "z/k"], &EXTRA, &[]);
                let mount = fixture.temp.path().join("s/c/mnt");
                std::os::unix::fs::symlink("gone", mount.join("link")).expect("dangling link");
                fixture.mounts.push((mount, OTHER));
                let half = |one_file_system| {
                    options(timing)
                        .recursive(true)
                        .relative_paths(true)
                        .copy_links(true)
                        .one_file_system(one_file_system)
                };
                let result = fixture.try_run(
                    &["a", "c", "z"],
                    LocalCopyExecution::Apply,
                    half(!sender).with_local_sender(half(sender)),
                );
                let cell = (sender, timing);
                if sender {
                    result.expect("the link is never read");
                    fixture.check(&["c/mnt/old"], &["a/old", "c/old", "z/old"], cell);
                } else {
                    let error = result.expect_err("dangling link");
                    assert!([23, 24].contains(&error.exit_code()), "{cell:?}: {error}");
                    fixture.check(&EXTRA, &[], cell);
                }
            }
        }
    }

    /// The destination is a symlink that is pointed at another tree while the
    /// run looks up a device. `a/mnt` is a mount point, `b/mnt` an ordinary
    /// directory with the same contents: whichever lookup the swap comes
    /// before, the mounted files stay.
    ///
    /// upstream: main.c:809 enters the destination, and generator.c:451 stats
    /// every directory of the pass relative to it.
    #[test]
    fn a_swapped_destination_link_does_not_open_a_mount_point() {
        use std::cell::Cell;
        use std::os::unix::fs::{MetadataExt, symlink};
        use std::rc::Rc;

        struct Unpin;
        impl Drop for Unpin {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }

        for timing in TIMINGS {
            let mut swaps = 0;
            for swap_before in 1..=40 {
                let temp = tempdir().expect("tempdir");
                let root = temp.path().to_path_buf();
                fs::create_dir(root.join("s")).expect("source");
                fs::write(root.join("s/k"), "k").expect("source file");
                for tree in ["a", "b"] {
                    fs::create_dir_all(root.join(tree).join("mnt/sub")).expect("tree");
                    fs::write(root.join(tree).join("mnt/old"), "old").expect("file");
                    fs::write(root.join(tree).join("mnt/sub/old"), "old").expect("file");
                }
                symlink("a", root.join("d")).expect("link");
                symlink("b", root.join("d.new")).expect("link");
                let mount = fs::metadata(root.join("a/mnt")).expect("stat").ino();

                let calls = Rc::new(Cell::new(0));
                let seen = Rc::clone(&calls);
                let link = root.clone();
                let args = [
                    root.join("s/").into_os_string(),
                    root.join("d/").into_os_string(),
                ];
                let plan = LocalCopyPlan::from_operands(&args).expect("plan");
                let _unpin = Unpin;
                let result = with_device_id_override(
                    move |_, inode| {
                        seen.set(seen.get() + 1);
                        if seen.get() == swap_before {
                            fs::rename(link.join("d.new"), link.join("d")).expect("swap");
                        }
                        Some(if inode == Some(mount) { MOUNT } else { ROOT })
                    },
                    || plan.execute_with_options(LocalCopyExecution::Apply, options(timing)),
                );
                for kept in ["a/mnt/old", "a/mnt/sub/old"] {
                    assert!(
                        root.join(kept).exists(),
                        "{kept} must survive: {timing:?}, swap before lookup {swap_before}, {result:?}"
                    );
                }
                if calls.get() < swap_before {
                    break;
                }
                swaps += 1;
            }
            assert!(swaps > 1, "the run must look devices up: {timing:?}");
        }
    }
}
