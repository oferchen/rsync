//! `--relative --delete`: the filter files of the directories above an operand.
//!
//! Such a directory is listed without its contents. The delete pass reads its
//! rules, which protect what lies below, and deletes nothing in it.
//!
//! upstream: generator.c:417-420 `do_delete_pass()`, generator.c:1965-1966
//! `recv_generator()`, generator.c:2885-2886 `generate_files()`.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use engine::local_copy::{
    DeleteTiming, DirMergeOptions, DirMergeRule, FilterProgram, FilterProgramEntry, LocalCopyError,
    LocalCopyExecution, LocalCopyOptions, LocalCopyPlan,
};
use tempfile::{TempDir, tempdir};

const TIMINGS: [DeleteTiming; 4] = [
    DeleteTiming::During,
    DeleteTiming::Before,
    DeleteTiming::Delay,
    DeleteTiming::After,
];

/// A source with a file in each directory, and a destination where each of
/// `swept` holds the extra files `old` and `extra`.
fn trees(swept: &[&str], rules: &[(&str, &str)]) -> TempDir {
    let temp = tempdir().expect("tempdir");
    for dir in ["a/sub", "a/sub2", "a/b/sub", "b/sub"] {
        let dir = temp.path().join("src").join(dir);
        fs::create_dir_all(&dir).expect("source directory");
        fs::write(dir.join("k"), b"k").expect("source file");
    }
    for dir in swept {
        let dir = temp.path().join("dst").join(dir);
        fs::create_dir_all(&dir).expect("destination directory");
        for name in ["old", "extra"] {
            fs::write(dir.join(name), b"o").expect("destination file");
        }
    }
    for (file, text) in rules {
        fs::write(temp.path().join("dst").join(file), format!("{text}\n")).expect("rule file");
    }
    temp
}

fn copy(
    root: &Path,
    operands: &[&str],
    timing: DeleteTiming,
    options: LocalCopyOptions,
) -> Result<(), LocalCopyError> {
    execute(root, operands, timing, options, LocalCopyExecution::Apply)
}

fn execute(
    root: &Path,
    operands: &[&str],
    timing: DeleteTiming,
    options: LocalCopyOptions,
    execution: LocalCopyExecution,
) -> Result<(), LocalCopyError> {
    let program = FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
        ".rules",
        DirMergeOptions::default(),
    ))])
    .expect("filter program");
    let options = options
        .recursive(true)
        .relative_paths(true)
        .with_filter_program(Some(program));
    let options = match timing {
        DeleteTiming::During => options.delete(true),
        DeleteTiming::Before => options.delete_before(true),
        DeleteTiming::Delay => options.delete_delay(true),
        DeleteTiming::After => options.delete_after(true),
    };
    assert_eq!(options.delete_timing(), Some(timing));
    let operands: Vec<OsString> = operands
        .iter()
        .map(|operand| format!("{}/./{operand}", root.join("src").display()).into())
        .chain([root.join("dst").into_os_string()])
        .collect();
    LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(execution, options)
        .map(drop)
}

/// The extra files still in `swept`, in its order.
fn kept(root: &Path, swept: &[&str]) -> Vec<String> {
    swept
        .iter()
        .flat_map(|dir| ["extra", "old"].map(|name| format!("{dir}/{name}")))
        .filter(|name| root.join("dst").join(name).exists())
        .collect()
}

struct Case {
    name: &'static str,
    operands: &'static [&'static str],
    swept: &'static [&'static str],
    rules: &'static [(&'static str, &'static str)],
    kept: &'static [&'static str],
}

/// The results of rsync 3.5.2, the same with each delete option.
const CASES: &[Case] = &[
    Case {
        name: "the parent's rules protect below it",
        operands: &["a/sub"],
        swept: &["a/sub"],
        rules: &[("a/.rules", "P old")],
        kept: &["a/sub/old"],
    },
    Case {
        name: "nothing is deleted in the parent itself",
        operands: &["a/sub"],
        swept: &["a", "a/sub"],
        rules: &[("a/.rules", "P old")],
        kept: &["a/extra", "a/old", "a/sub/old"],
    },
    Case {
        name: "every parent counts",
        operands: &["a/b/sub"],
        swept: &["a/b/sub"],
        rules: &[("a/.rules", "P old"), ("a/b/.rules", "P extra")],
        kept: &["a/b/sub/extra", "a/b/sub/old"],
    },
    Case {
        name: "the rules nearer to the file win",
        operands: &["a/b/sub"],
        swept: &["a/b/sub"],
        rules: &[("a/.rules", "P old"), ("a/b/.rules", "R old")],
        kept: &[],
    },
    Case {
        name: "the destination itself is not listed",
        operands: &["a/sub"],
        swept: &["a/sub"],
        rules: &[(".rules", "P old")],
        kept: &[],
    },
    Case {
        name: "a leading ./ lists the destination itself",
        operands: &["./a/sub"],
        swept: &["a/sub"],
        rules: &[(".rules", "P old")],
        kept: &["a/sub/old"],
    },
    Case {
        name: "the rules end with their directory",
        operands: &["a/sub", "b/sub"],
        swept: &["a/sub", "b/sub"],
        rules: &[("a/.rules", "P old")],
        kept: &["a/sub/old"],
    },
    Case {
        name: "the rules of a deeper parent end there too",
        operands: &["a/b/sub", "a/sub"],
        swept: &["a/b/sub", "a/sub"],
        rules: &[("a/b/.rules", "P old")],
        kept: &["a/b/sub/old"],
    },
    Case {
        name: "a parent that is left and entered again",
        operands: &["a/sub", "b/sub", "a/sub2"],
        swept: &["a/sub", "b/sub", "a/sub2"],
        rules: &[("a/.rules", "P old")],
        kept: &["a/sub/old", "a/sub2/old"],
    },
];

#[test]
fn delete_pass_reads_the_rules_of_listed_parents() {
    for case in CASES {
        for timing in TIMINGS {
            let temp = trees(case.swept, case.rules);
            copy(temp.path(), case.operands, timing, LocalCopyOptions::new()).expect("copy");
            assert_eq!(
                kept(temp.path(), case.swept),
                case.kept,
                "{}, {timing:?}",
                case.name
            );
        }
    }
}

/// The rules behind a symlink count when the copy follows it.
///
/// They do not when a directory takes the symlink's place, or when the copy may
/// not pass it; then nothing behind it is deleted. The results of rsync 3.5.2.
#[cfg(unix)]
#[test]
fn rules_behind_a_symlink_count_when_the_copy_follows_it() {
    let followed = LocalCopyOptions::new().implied_dirs(false);
    let rows = [
        ("replaced", "real", LocalCopyOptions::new(), false),
        (
            "kept by --keep-dirlinks",
            "real",
            LocalCopyOptions::new().keep_dirlinks(true),
            true,
        ),
        ("kept by --no-implied-dirs", "real", followed.clone(), true),
        ("absolute", "/", followed.clone(), false),
        ("leaves the destination", "../out", followed, false),
    ];
    for timing in TIMINGS {
        for (name, target, options, swept) in &rows {
            let row = format!("{name}, {timing:?}");
            let temp = trees(&["real/sub", "../out/sub"], &[("real/.rules", "P old")]);
            let root = temp.path();
            fs::write(root.join("out/.rules"), "P old\n").expect("rule file");
            let refused = *target != "real";
            let target = match *target {
                "/" => root.join("dst/real"),
                relative => relative.into(),
            };
            std::os::unix::fs::symlink(target, root.join("dst/a")).expect("symlink");

            let result = copy(root, &["a/sub"], timing, options.clone());

            assert_eq!(result.is_err(), refused, "{row}: {result:?}");
            let left = kept(root, &["real/sub", "../out/sub"]);
            let all = [
                "real/sub/extra",
                "real/sub/old",
                "../out/sub/extra",
                "../out/sub/old",
            ];
            assert_eq!(left, all[usize::from(*swept)..], "{row}");
        }
    }
}

/// The destination argument may be a symlink; the rules in the directory it
/// leads to count when `./` lists that directory.
#[cfg(unix)]
#[test]
fn rules_of_a_symlinked_destination_count() {
    for timing in TIMINGS {
        let temp = trees(&["a/sub"], &[(".rules", "P old")]);
        let dst = temp.path().join("dst");
        fs::rename(&dst, temp.path().join("moved")).expect("rename");
        std::os::unix::fs::symlink("moved", &dst).expect("symlink");
        copy(temp.path(), &["./a/sub"], timing, LocalCopyOptions::new()).expect("copy");
        assert_eq!(kept(temp.path(), &["a/sub"]), ["a/sub/old"], "{timing:?}");
    }
}

/// A real run has put a directory in the place of the symlink before it reads
/// the rules. A dry run still finds the symlink, and must not report a filter
/// file behind it that the real run never opens.
#[cfg(unix)]
#[test]
fn a_dry_run_opens_no_filter_file_behind_a_symlink_that_the_copy_replaces() {
    for timing in TIMINGS {
        for execution in [LocalCopyExecution::DryRun, LocalCopyExecution::Apply] {
            let temp = trees(&["real/sub"], &[]);
            std::os::unix::fs::symlink("real", temp.path().join("dst/a")).expect("symlink");
            std::os::unix::fs::symlink(".rules", temp.path().join("dst/real/.rules"))
                .expect("symlink");
            let result = execute(
                temp.path(),
                &["a/sub"],
                timing,
                LocalCopyOptions::new(),
                execution,
            );
            assert!(result.is_ok(), "{execution:?}, {timing:?}: {result:?}");
        }
    }
}

/// Nobody can tell what an unopenable filter file protects, so nothing is deleted
/// from then on, but the files are copied. A symlink to itself fails for root too.
#[cfg(unix)]
#[test]
fn an_unopenable_filter_file_stops_the_deletions_and_not_the_copy() {
    let swept = ["a/sub", "b/sub"];
    for timing in TIMINGS {
        for (place, operand) in [("listed parent", "a/sub"), ("swept directory", "a")] {
            for ignore_errors in [false, true] {
                let row = format!("{place}, {timing:?}, ignore_errors {ignore_errors}");
                let temp = trees(&swept, &[]);
                std::os::unix::fs::symlink(".rules", temp.path().join("dst/a/.rules"))
                    .expect("symlink");
                let error = copy(
                    temp.path(),
                    &[operand, "b/sub"],
                    timing,
                    LocalCopyOptions::new().ignore_errors(ignore_errors),
                )
                .expect_err(&row);
                assert_eq!(error.exit_code(), 23, "{row}");
                assert_eq!(
                    kept(temp.path(), &swept),
                    ["a/sub/extra", "a/sub/old", "b/sub/extra", "b/sub/old"],
                    "{row}"
                );
                for dir in swept {
                    assert!(
                        temp.path().join("dst").join(dir).join("k").exists(),
                        "{row}: {dir}/k"
                    );
                }
            }
        }
    }
}

/// The same in an extra directory that the pass is about to delete.
#[cfg(unix)]
#[test]
fn an_unopenable_filter_file_keeps_the_extra_directory_it_is_in() {
    for timing in TIMINGS {
        let temp = trees(&["a/x"], &[]);
        std::os::unix::fs::symlink(".rules", temp.path().join("dst/a/x/.rules")).expect("symlink");
        let options = LocalCopyOptions::new().max_deletions(Some(100));
        let error = copy(temp.path(), &["a"], timing, options).expect_err("exit 23");
        assert_eq!(error.exit_code(), 23, "{timing:?}");
        assert_eq!(
            kept(temp.path(), &["a/x"]),
            ["a/x/extra", "a/x/old"],
            "{timing:?}"
        );
        assert!(temp.path().join("dst/a/sub/k").exists(), "{timing:?}");
    }
}

/// Only a file that exists and cannot be opened stops the deletions. A missing
/// one, and a directory of that name, mean that there are no rules.
#[test]
fn a_missing_filter_file_or_a_directory_in_its_place_stops_nothing() {
    for timing in TIMINGS {
        for operand in ["a/sub", "a"] {
            for directory in [false, true] {
                let temp = trees(&["a/sub"], &[]);
                if directory {
                    fs::create_dir(temp.path().join("dst/a/.rules")).expect("directory");
                }
                copy(temp.path(), &[operand], timing, LocalCopyOptions::new()).expect("copy");
                assert!(
                    kept(temp.path(), &["a/sub"]).is_empty(),
                    "{operand}, {timing:?}, directory {directory}"
                );
            }
        }
    }
}
